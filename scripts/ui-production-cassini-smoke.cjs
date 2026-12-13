// Release-compiled production client with isolated loopback REST/SSE; not runtime proof.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8153/');
assert.ok(['localhost', '127.0.0.1'].includes(base.hostname), 'loopback only');
const out = process.env.CASSINI_CAPTURE_DIR;
if (out) fs.mkdirSync(out, { recursive: true });
const near = (a, b, label, epsilon = .08) => assert.ok(Math.abs(a - b) < epsilon, `${label}: ${a} != ${b}`);
const event = status => ({ name: 'agent.status_changed', data: { type: 'agent_status_changed', id: 'atlas', status } });

(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  let context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  try {
    const wire = () => context.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({ type: 'welcome', user_id: 'test-user', positions: [], users: [] }));
      socket.onMessage(() => {});
    });
    await wire();
    const control = async data => assert.equal((await context.request.post(new URL('/__test/control', base).href, { data })).status(), 200);
    await control({ reset: true, history: { atlas: [{ seq: 1, role: 'user', content: 'Compare the two drafts.', created_at: 1, from: 'user:test-user' }], juniper: [] } });
    let page = await context.newPage();
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.clock.install();
    await page.goto(new URL('?ui-production=1', base).href);
    await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().click();
    await page.locator('.cv-working').waitFor({ state: 'detached' });
    await page.evaluate(() => document.fonts.ready);
    await control({ events: [event('executing')] });
    await page.locator('.cv-working-ink').waitFor();
    await page.waitForFunction(() => document.querySelector('.cv-working-ink')?.style.getPropertyValue('--cv-light-edge'));
    await page.clock.pauseAt(await page.evaluate(() => Date.now() + 100));
    const read = () => page.evaluate(() => {
      const svg = document.querySelector('.cv-cassini-planet'), ink = document.querySelector('.cv-working-ink');
      const rect = e => { const r = e.getBoundingClientRect(); return { x: r.x, y: r.y, width: r.width, height: r.height }; };
      return { light: svg.querySelector('radialGradient').getAttribute('gradientTransform'),
        ring: [...svg.querySelectorAll('path')].map(p => [p.getAttribute('d'), p.parentElement.getAttribute('transform')]),
        svg: rect(svg), ink: rect(ink), slot: rect(document.querySelector('.cv-working')),
        edge: parseFloat(ink.style.getPropertyValue('--cv-light-edge')), x: parseFloat(ink.style.getPropertyValue('--cv-light-x')), y: parseFloat(ink.style.getPropertyValue('--cv-light-y')),
        font: getComputedStyle(ink).fontSize, clip: getComputedStyle(ink).backgroundClip,
        avatars: [...document.querySelectorAll('.ui-shell-avatar-working > .cv-cassini-avatar')].map(e => ({ light: e.querySelector('radialGradient').getAttribute('gradientTransform'), animation: getComputedStyle(e).animationName })),
        status: document.querySelector('.cv-working').getAttribute('role'), live: document.querySelector('.cv-working').getAttribute('aria-live'),
        text: document.querySelector('.cv-working').textContent };
    });
    const geometry = value => {
      const [x, y] = value.light.match(/[-\d.]+/g).map(Number), tilt = -20 * Math.PI / 180;
      const X = x * Math.cos(tilt) - y * Math.sin(tilt), Y = x * Math.sin(tilt) + y * Math.cos(tilt);
      near(value.x, value.svg.x + 11 - value.ink.x + X * .22, 'cone origin x');
      near(value.y, value.svg.y + 8 - value.ink.y + Y * .22, 'cone origin y');
      near(value.edge, Math.atan2(Y, X) * 180 / Math.PI + 66, 'radially outward cone');
      assert.equal(value.font, '11px'); assert.equal(value.clip, 'text');
      near(value.svg.width, 22, 'mark width'); near(value.svg.height, 16, 'mark height');
      near(value.slot.height, 16 + Math.max(value.svg.height, value.ink.height), 'unchanged status padding');
      assert.equal(value.status, 'status'); assert.equal(value.live, 'polite'); assert.equal(value.text, 'Working…');
      assert.ok(value.avatars.length >= 2, 'executing avatar retains both halves');
      for (const avatar of value.avatars) { assert.equal(avatar.light, value.light, 'shared phase'); assert.equal(avatar.animation, 'none', 'rings never wobble'); }
    };
    const first = await read(); geometry(first);
    const phases = {};
    // Advance the browser clock, not a test-only product control. Recover the exact rendered phase.
    for (const [name, angle] of Object.entries({ upper: -13, across: 0, lower: 12, away: 160 })) {
      const target = angle * Math.PI / 180 + 20 * Math.PI / 180;
      const a = Math.atan2(43 * Math.sin(target), 14 * Math.cos(target));
      const sec = ((a / (2 * Math.PI) - .09) * 6 + 6) % 6;
      const now = await page.evaluate(() => performance.now());
      await page.clock.runFor(Math.ceil((sec * 1000 - now % 6000 + 6000) % 6000));
      const value = await read(); geometry(value); assert.deepEqual(value.ring, first.ring, 'fixed split geometry');
      phases[name] = value;
      if (out) {
        await page.locator('.cv-working').screenshot({ path: path.join(out, `${name}-status.png`) });
        await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().screenshot({ path: path.join(out, `${name}-avatar.png`) });
      }
    }
    const beforeLoop = await read(); await page.clock.runFor(6000); const loop = await read();
    geometry(loop); assert.equal(loop.light, beforeLoop.light, 'six-second loop closes');
    console.log('PASS actual-scale phases: fixed rings, tilted glint/cone origins, glyph mask, shared avatar phase, six-second loop, status/a11y/layout');

    // Clock installation is BrowserContext-wide. Lifecycle needs a wholly fresh
    // context with native RAF/timers, not another page inheriting the virtual clock.
    await context.close();
    context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    await wire();
    page = await context.newPage();
    await page.bringToFront();
    page.on('pageerror', error => errors.push(error.message));
    await page.goto(new URL('?ui-production=1', base).href);
    await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().click();
    await control({ events: [event('executing')] });
    await page.locator('.cv-working-ink').waitFor();
    await page.evaluate(() => document.fonts.ready);
    const statusLight = '.cv-cassini-planet radialGradient';
    const avatarLights = '.ui-shell-avatar-working .cv-cassini-avatar radialGradient';
    const lit = 'translate(30.4056 9.8995)';
    const awaitLight = (selector, light, equal = true) => page.waitForFunction(({ selector, light, equal }) => {
      const nodes = [...document.querySelectorAll(selector)];
      return nodes.length > 0 && nodes.every(e => (e.getAttribute('gradientTransform') === light) === equal);
    }, { selector, light, equal });
    const moving = async selector => {
      // Require two subsequent observed updates, not just refresh's first paint.
      for (let step = 0; step < 2; ++step) {
        const before = await page.locator(selector).first().getAttribute('gradientTransform');
        await awaitLight(selector, before, false);
      }
    };
    const sharedPhase = () => page.waitForFunction(() => {
      const light = document.querySelector('.cv-cassini-planet radialGradient')?.getAttribute('gradientTransform');
      const avatars = [...document.querySelectorAll('.ui-shell-avatar-working .cv-cassini-avatar radialGradient')];
      return light && avatars.length > 0 && avatars.every(e => e.getAttribute('gradientTransform') === light);
    });
    // Assert on every native rendered frame, not after a wall-clock sleep that
    // could falsely pass while RAF is stalled. A timeout makes stalled rendering fail.
    const stableFrames = (target, expected, label) => page.evaluate(({ target, expected, label }) => new Promise((resolve, reject) => {
      const sample = () => (target === '@retained' ? window.cassiniRetained
        : target === '@departed' ? [window.cassiniDeparted]
          : [...document.querySelectorAll(target)]).map(e => e.getAttribute('gradientTransform'));
      const timeout = setTimeout(() => reject(new Error(`${label}: native frames stalled`)), 3000);
      let count = 0;
      const check = () => {
        if (JSON.stringify(sample()) !== JSON.stringify(expected)) {
          clearTimeout(timeout); reject(new Error(`${label}: light changed during frame ${count}`)); return;
        }
        if (++count === 30) { clearTimeout(timeout); resolve(); } else requestAnimationFrame(check);
      };
      requestAnimationFrame(check);
    }), { target, expected, label });
    // MQL change is a native browser rendering event, not a mocked-clock timer.
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await awaitLight(statusLight, lit);
    const reduced = await read(); await stableFrames(statusLight, [lit], 'static reduced motion');
    assert.equal(reduced.light, 'translate(30.4056 9.8995)', 'reduced motion freezes the approved lit frame'); geometry(reduced);
    if (out) await page.screenshot({ path: path.join(out, 'reduced-production.png') });
    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await moving(statusLight);
    assert.notEqual((await read()).light, reduced.light, 'live preference resumes animation');
    await page.evaluate(() => { window.cassiniRetained = [...document.querySelectorAll('.cv-cassini-avatar radialGradient,.cv-cassini-planet radialGradient')]; });
    await control({ events: [event('idle')] });
    await page.locator('.cv-working').waitFor({ state: 'detached' });
    const retained = () => page.evaluate(() => window.cassiniRetained.map(e => e.getAttribute('gradientTransform')));
    await page.waitForFunction(() => window.cassiniRetained.every(e => !e.isConnected));
    const idle = await retained(); await stableFrames('@retained', idle, 'idle/unmounted RAF teardown');
    await control({ events: [event('executing')] }); await page.locator('.cv-working-ink').waitFor(); await moving(statusLight); await sharedPhase(); geometry(await read());
    assert.equal(await page.evaluate(() => document.hidden), false, 'native lifecycle page is visible');
    await page.evaluate(() => {
      Object.defineProperty(document, 'hidden', { configurable: true, value: true });
      document.dispatchEvent(new Event('visibilitychange'));
    });
    const hidden = await read(); await stableFrames(statusLight, [hidden.light], 'hidden RAF gating');
    await page.evaluate(() => { delete document.hidden; document.dispatchEvent(new Event('visibilitychange')); });
    assert.equal(await page.evaluate(() => document.hidden), false, 'native visibility restored');
    await page.waitForFunction(light => document.querySelector('.cv-cassini-planet radialGradient')?.getAttribute('gradientTransform') !== light, hidden.light);
    await moving(statusLight);
    assert.notEqual((await read()).light, hidden.light, 'visible resumes');
    await page.emulateMedia({ forcedColors: 'active' });
    assert.equal(await page.locator('.cv-working-ink').evaluate(e => getComputedStyle(e).backgroundImage), 'none');
    await page.emulateMedia({ forcedColors: 'none' });
    assert.equal(await page.getByRole('button', { name: /^(Prior glint|Trace rays|Across type|Loop)$/ }).count(), 0);
    // The running sidebar survives navigation on the same document clock.
    const fixture = await (await context.request.get(new URL('/__test/state', base).href)).json();
    fixture.agents.atlas.status = 'executing';
    for (let i = 1; i <= 4; i++) {
      fixture.agents[`child-${i}`] = { ...fixture.agents.juniper, id: `child-${i}`, title: `Child ${i}`,
        status: i === 1 ? 'executing' : 'idle', parent_id: 'atlas' };
    }
    await control({ agents: fixture.agents });
    await page.evaluate(() => localStorage.setItem('saturn_ui_favorites:test-user', '["atlas"]'));
    await page.reload();
    await page.locator('.ui-shell-tree [data-agent-id="atlas"] .ui-shell-agent-row').first().click();
    await page.locator('.cv-working-ink').waitFor();
    await page.evaluate(() => { window.cassiniDeparted = document.querySelector('.cv-cassini-planet radialGradient'); });
    await page.locator('.ui-shell-tree .ui-shell-agent-row').filter({ hasText: 'Juniper' }).first().click();
    await page.locator('.cv-working').waitFor({ state: 'detached' });
    const departed = () => page.evaluate(() => window.cassiniDeparted.getAttribute('gradientTransform'));
    const oldLight = await departed(); await stableFrames('@departed', [oldLight], 'navigation unmount cancels departed status RAF');
    await page.getByRole('button', { name: 'Collapse sidebar', exact: true }).click();
    await page.waitForFunction(() => document.querySelector('.ui-shell-sidebar').getBoundingClientRect().width === 46);
    const verifyEdges = rows => rows.evaluateAll(nodes => {
      // Hit-test interior painted points nearest each horizontal tip, ignoring
      // the SVG boxes (which need not fit inside the scroller themselves).
      return nodes.map(row => {
        const paths = [...row.querySelectorAll('.cv-cassini-avatar path[fill^="url"]')];
        const tips = [];
        for (const path of paths) {
          path.style.pointerEvents = 'visiblePainted';
          const bounds = path.getBBox(), matrix = path.getScreenCTM();
          for (let x = bounds.x; x < bounds.x + bounds.width; x += 0.5) {
            for (let y = bounds.y; y < bounds.y + bounds.height; y += 0.5) {
              const point = new DOMPoint(x, y);
              if (path.isPointInFill(point)) tips.push(point.matrixTransform(matrix));
            }
          }
        }
        tips.sort((a, b) => a.x - b.x);
        const left = tips[0], right = tips.at(-1);
        const painted = p => row.contains(document.elementFromPoint(p.x, p.y)) &&
          document.elementFromPoint(p.x, p.y)?.closest('.cv-cassini-avatar') !== null;
        const result = [painted(left), painted(right)];
        for (const path of paths) path.style.removeProperty('pointer-events');
        return { label: row.getAttribute('aria-label'), edges: result };
      });
    });
    const workingRows = page.locator('.ui-shell-sidebar :is(.ui-shell-agent-row,.ui-shell-favorite-row):has(.ui-shell-avatar-working)');
    await workingRows.filter({ hasText: 'Child 1' }).waitFor();
    await page.locator('.ui-shell-favorite-row:has(.ui-shell-avatar-working)').waitFor();
    for (const {label, edges} of await verifyEdges(workingRows)) assert.deepEqual(edges, [true, true], `${label}: both ring tips are painted`);
    const treeRow = page.locator('.ui-shell-tree [data-agent-id="atlas"] .ui-shell-agent-row').first();
    await treeRow.click();
    await page.locator('.cv-working-ink').waitFor();
    const samples = await page.evaluate(() => new Promise((resolve, reject) => {
      const open = document.querySelector('.ui-shell-new');
      const row = document.querySelector('.ui-shell-tree [data-agent-id="atlas"] .ui-shell-agent-row');
      const lights = [...row.querySelectorAll('.cv-cassini-avatar radialGradient')];
      let phase = '', count = 0;
      const seen = {};
      const timeout = setTimeout(() => reject(new Error('navigation frames stalled')), 3000);
      const tick = time => {
        try {
          const values = lights.map(e => e.getAttribute('gradientTransform'));
          if (lights.length !== 2 || !lights.every(e => e.isConnected) || values[0] !== values[1]) throw Error('split avatar lost its shared phase');
          const [x, y] = values[0].match(/[-\d.]+/g).map(Number);
          const actual = Math.atan2(y / 14, x / 43);
          const expected = (time / 6000 + .09) * Math.PI * 2;
          const delta = Math.atan2(Math.sin(actual - expected), Math.cos(actual - expected));
          if (Math.abs(delta) > 0.12) throw Error(`avatar phase jumped or paused: ${delta}`);
          const current = document.querySelector('.ui-shell').dataset.phase;
          if (current !== phase) { phase = current; count = 0; }
          seen[phase] = (seen[phase] || 0) + 1;
          count++;
          if (count === 5 && !seen.start) open.click();
          if (phase === 'start' && count === 16) row.click();
          if (phase === 'chat' && seen.start && count === 8) { clearTimeout(timeout); resolve(seen); return; }
          requestAnimationFrame(tick);
        } catch (error) { clearTimeout(timeout); reject(error); }
      };
      requestAnimationFrame(tick);
    }));
    assert.ok(samples.start >= 16 && samples.chat >= 8, 'continuous motion on Start and after returning');
    await page.locator('.cv-working-ink').waitFor();
    await page.evaluate(() => document.querySelector('.ui-shell').classList.add('ui-shell-reduced'));
    await awaitLight(statusLight, lit);
    await stableFrames(statusLight, [lit], 'app reduced motion is static');
    await page.evaluate(() => document.querySelector('.ui-shell').classList.remove('ui-shell-reduced'));
    await moving(statusLight);
    await page.getByRole('button', { name: 'New chat', exact: true }).click();
    await page.locator('.ui-shell-start').waitFor();
    await moving(avatarLights);
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await awaitLight(avatarLights, lit);
    const onStart = await page.locator(avatarLights).count();
    await stableFrames(avatarLights, Array(onStart).fill(lit), 'Start honors reduced motion');
    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await treeRow.click();
    await page.locator('.cv-working-ink').waitFor();
    console.log('PASS both rail edges, continuous Start→chat motion, and reduced motion');

    // Exercise the existing image/error fallback through the production REST projection.
    const state = await (await context.request.get(new URL('/__test/state', base).href)).json();
    state.agents.atlas.status = 'executing'; state.agents.atlas.avatar_path = '/fixture-avatar.svg';
    await page.route('**/fixture-avatar.svg', route => route.fulfill({ contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" width="31" height="31"><rect width="31" height="31" fill="#34586b"/><circle cx="16" cy="12" r="6" fill="#f0d2a2"/></svg>' }));
    await control({ agents: state.agents }); await page.reload();
    const imageRow = page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first();
    await imageRow.locator('.ui-shell-avatar-image').waitFor();
    await imageRow.locator('.ui-shell-avatar-image').evaluate(image => image.decode());
    assert.ok(await page.locator('.ui-shell-avatar-working > .cv-cassini-avatar').count() >= 2);
    if (out) await page.screenshot({ path: path.join(out, 'image-production.png') });
    await imageRow.locator('.ui-shell-avatar-image').dispatchEvent('error');
    await imageRow.locator('.ui-shell-avatar-glyph').waitFor();
    assert.equal(await imageRow.locator('.ui-shell-avatar-image').count(), 0);
    assert.ok(await page.locator('.ui-shell-avatar-working > .cv-cassini-avatar').count() >= 2);
    assert.deepEqual(errors, [], 'no browser errors');
    if (out) fs.writeFileSync(path.join(out, 'phases.json'), JSON.stringify(phases, null, 2));
    console.log('PASS image avatar + existing fallback, no prototype controls or browser errors');
  } finally { await context.close(); await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
