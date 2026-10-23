// Integrated fixture-gallery delivery gate. Not a substitute for each lane's
// interaction tests or independent visual review.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { chromium } = require('playwright-core');

(async () => {
  const base = new URL(process.env.UI_GALLERY_URL || 'http://127.0.0.1:8117/');
  const proxy = process.env.UI_PROXY;
  const browser = await chromium.launch({
    headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}),
    ...(proxy ? {
      proxy: { server: proxy },
      args: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1', '--disable-quic'],
    } : {}),
    // Certificate validation is deliberately not bypassed.
  });
  const runtimeTraffic = [], externalTraffic = [], errors = [], assetFailures = [];
  const responses = [], approvedArt = [];
  const imageResponses = new Map();
  const animationFrames = bytes => {
    assert.equal(bytes.toString('ascii', 0, 4), 'RIFF', 'delivered motion has a RIFF container');
    assert.equal(bytes.toString('ascii', 8, 12), 'WEBP', 'delivered motion is WebP');
    assert.equal(bytes.readUInt32LE(4) + 8, bytes.length, 'complete delivered WebP, not a truncated response');
    let frames = 0, cursor = 12;
    while (cursor + 8 <= bytes.length) {
      const kind = bytes.toString('ascii', cursor, cursor + 4);
      const size = bytes.readUInt32LE(cursor + 4);
      assert.ok(cursor + 8 + size <= bytes.length, 'complete WebP chunk');
      if (kind === 'ANMF') frames++;
      cursor += 8 + size + (size & 1);
    }
    assert.equal(cursor, bytes.length, 'valid WebP chunk padding');
    return frames;
  };
  const context = await browser.newContext();
  try {
    await context.addInitScript(() => {
      window.__fixtureStorageCalls = [];
      for (const key of ['getItem', 'setItem', 'removeItem', 'clear', 'key']) {
        const original = Storage.prototype[key];
        Storage.prototype[key] = function (...args) {
          window.__fixtureStorageCalls.push(key);
          return original.apply(this, args);
        };
      }
    });
    const page = await context.newPage();
    page.on('pageerror', error => errors.push(String(error)));
    page.on('request', request => {
      const url = new URL(request.url());
      if (/\/api\/|\/ws(?:\?|$)/.test(url.pathname)) runtimeTraffic.push(request.url());
      if (['http:', 'https:'].includes(url.protocol) && url.origin !== base.origin) externalTraffic.push(request.url());
    });
    page.on('websocket', socket => {
      if (new URL(socket.url()).pathname !== '/_dioxus') runtimeTraffic.push(socket.url());
    });
    page.on('response', response => {
      const pathname = new URL(response.url()).pathname;
      if (response.status() >= 400 && !pathname.endsWith('/favicon.ico')) {
        assetFailures.push({ url: response.url(), status: response.status() });
      }
      if (/\.(?:webp|png)$/i.test(pathname)) imageResponses.set(response.url(), response);
      if (/\.(?:js|wasm|css)$/.test(pathname)) {
        responses.push({ path: pathname, status: response.status(), type: response.headers()['content-type'] });
      }
    });
    const screenshots = process.env.UI_SCREENSHOTS;
    if (screenshots) fs.mkdirSync(screenshots, { recursive: true });
    const names = ['foundation', 'shell', 'conversation', 'settings', 'loadout', 'composed'];
    for (const name of names) {
      const url = new URL(base);
      url.searchParams.set('ui-gallery', '1');
      url.searchParams.set('surface', name);
      await page.setViewportSize({ width: 1440, height: 1000 });
      await page.emulateMedia({ reducedMotion: 'no-preference' });
      await page.goto(url.toString(), { waitUntil: 'networkidle' });
      const surface = page.locator(`[data-ui-surface="${name}"]`);
      await surface.waitFor();
      assert.ok((await surface.innerText()).trim().length > 20, `${name} rendered actual UI, not just a wrapper`);
      if (name === 'shell' || name === 'composed') {
        // Read the bytes of the actual image response the browser received,
        // not the source file or a guessed/stale filename. Image optimization
        // once flattened the 120-frame animation despite a correct source hash.
        for (const [selector, type, expected, frames] of [
          ['.ui-shell-planet-motion', 'image/webp', 'a62759f89d85d3c2b6bf341f091d263b9f3a591483b86ab67edfad495aa2e4a6', 120],
          ['.ui-shell-planet-still', 'image/png', 'f50ebd5bbdd6024fc025ef14471bebd89592ba0e59fa1b826e33846b47c61c20', null],
        ]) {
          const src = await surface.locator(selector).evaluate(e => e.currentSrc || e.src);
          assert.equal(new URL(src).origin, base.origin, 'approved art remains same-origin');
          const response = imageResponses.get(src);
          assert.ok(response, `${name} browser actually requested ${selector}`);
          assert.equal(response.status(), 200);
          assert.ok(response.headers()['content-type']?.startsWith(type), `${selector} has correct delivered MIME`);
          const bytes = await response.body();
          const sha256 = createHash('sha256').update(bytes).digest('hex');
          assert.equal(sha256, expected, `${name} ${selector} preserves approved bytes through the compiled delivery`);
          if (frames !== null) assert.equal(animationFrames(bytes), frames, 'delivered planet retains all 120 animation frames');
          approvedArt.push({ surface: name, path: new URL(src).pathname, sha256, bytes: bytes.length, frames });
        }
      }
      for (const size of [{ width: 1440, height: 1000 }, { width: 960, height: 720 },
        { width: 390, height: 700 }, { width: 320, height: 480 }]) {
        await page.setViewportSize(size);
        assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), true,
          `${name} has no document-level horizontal overflow at ${size.width}`);
      }
      await page.emulateMedia({ reducedMotion: 'reduce' });
      if (screenshots) {
        await page.setViewportSize({ width: 1440, height: 1000 });
        await page.screenshot({ path: path.join(screenshots, `playground-${name}.png`) });
      }
      assert.deepEqual(await page.evaluate(() => window.__fixtureStorageCalls), [], `${name} does not read or mutate browser storage`);
    }
    const nav = page.getByRole('navigation', { name: 'Playground surfaces', exact: true });
    await nav.getByRole('button', { name: 'Foundation', exact: true }).click();
    await page.locator('[data-ui-surface="foundation"]').waitFor();
    await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
    await page.getByRole('dialog', { name: 'Settings', exact: true }).waitFor();
    await page.keyboard.press('Escape');
    await page.getByRole('dialog', { name: 'Settings', exact: true }).waitFor({ state: 'detached' });
    assert.deepEqual(await context.cookies(), [], 'fixtures do not establish a session');
    assert.deepEqual(runtimeTraffic, [], 'no runtime/API/SSE/collaboration traffic');
    assert.deepEqual(externalTraffic, [], 'no external-service traffic');
    assert.deepEqual(assetFailures, [], 'all delivered assets load');
    assert.deepEqual(errors, [], 'no browser exceptions');
    assert.ok(responses.some(r => r.path.endsWith('.wasm') && r.type?.startsWith('application/wasm')), 'actual WASM loaded');
    assert.ok(responses.some(r => r.path.endsWith('.js') && /javascript/.test(r.type)), 'actual modules loaded');
    console.log(JSON.stringify({ result: 'pass', surfaces: names, runtimeTraffic, externalTraffic,
      errors, assetFailures, approvedArt, assets: [...new Map(responses.map(r => [r.path, r])).values()],
      checks: ['real module/WASM delivery', 'byte-exact art and 120 delivered animation frames', 'six fixture roots', 'surface navigation',
        'foundation dialog', 'desktop/narrow/reduced motion', 'no browser storage/session', 'network isolation'] }, null, 2));
  } finally {
    await context.close();
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
