// Interaction seams between independently implemented controlled surfaces.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
(async () => {
  const proxy = process.env.UI_PROXY;
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}),
    ...(proxy ? { proxy: { server: proxy }, args: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1', '--disable-quic'] } : {}) });
  try {
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const errors = [], traffic = [];
    page.on('pageerror', e => errors.push(String(e)));
    page.on('request', r => { if (/\/api\/|\/ws(?:\?|$)/.test(new URL(r.url()).pathname)) traffic.push(r.url()); });
    page.on('websocket', s => traffic.push(s.url()));
    await page.goto(process.env.UI_COMPOSED_URL || 'http://127.0.0.1:8122/?ui-gallery=1&surface=composed');
    const root = page.locator('.ui-composed-preview'); await root.waitFor();
    // Dioxus mounts before its route stylesheets necessarily finish on a cold
    // navigation. Start the animation-settle timer only after the real styles
    // apply; the final size/containment/center-hit assertions remain unchanged.
    const stylesReady = () => page.waitForFunction(() => {
      const composer = document.querySelector('.ui-composed-preview .cv-composer');
      const sidebar = document.querySelector('.ui-composed-preview .ui-shell-sidebar');
      return composer && sidebar && getComputedStyle(composer).display === 'flex' &&
        getComputedStyle(composer).boxSizing === 'border-box' &&
        getComputedStyle(sidebar).position === 'absolute';
    });
    await stylesReady();
    const shell = root.locator('.ui-shell');
    const button = name => root.getByRole('button', { name, exact: true });
    const draft = root.getByRole('textbox', { name: 'Message', exact: true });
    const choose = async name => {
      const agent = shell.getByRole('button', { name: `${name} · Idle`, exact: true }).last();
      if (!(await agent.isVisible())) await button('Expand sidebar').click();
      await agent.click();
    };
    assert.equal(await shell.locator('.ui-shell-product').evaluate(e => e.inert), false);
    await page.waitForTimeout(800);
    assert.ok(Math.abs((await shell.locator('.ui-shell-sidebar').boundingBox()).width - 280) < 1, 'fresh composed sidebar starts at 280px');
    assert.equal(await shell.getByRole('button', { name:'Agents', exact:true }).locator('.ui-shell-count').count(), 0, 'Agents heading has no count');
    const needsHeading = shell.locator('.ui-shell-needs > .ui-shell-section-toggle');
    assert.equal(await needsHeading.getAttribute('aria-expanded'), 'true');
    assert.equal(await needsHeading.locator('.ui-shell-count').count(), 0, 'expanded Needs you hides its heading total');
    await needsHeading.click();
    assert.equal(await needsHeading.locator('.ui-shell-count').textContent(), '2', 'collapsed Needs you displays its request total');
    await needsHeading.click();
    assert.equal(await needsHeading.locator('.ui-shell-count').count(), 0, 'Needs you heading total vanishes again when expanded');
    assert.ok(Math.abs((await shell.locator('.cv-composer').boundingBox()).height - 78) <= 1, 'canonical empty starting silhouette is 78px');
    assert.equal(await draft.getAttribute('placeholder'), 'What will you accomplish next?');
    assert.equal(await draft.evaluate(e => getComputedStyle(e).resize), 'none', 'no native resize corner in the canonical silhouette');
    assert.equal(await button('Send').locator('svg[aria-hidden="true"]').count(), 1, 'quiet icon send retains its accessible action name');
    await draft.fill('One shared composer');
    const identity = await draft.evaluate(e => (window.__composer = e, e.id));
    await button('Send').click();
    await page.waitForFunction(() => document.querySelector('.ui-shell').dataset.phase === 'chat');
    assert.equal(await draft.evaluate(e => e === window.__composer), true, 'transition retains one actual composer DOM');
    assert.equal(await draft.inputValue(), '');
    await page.waitForTimeout(800);
    assert.ok(Math.abs((await shell.locator('.cv-composer').boundingBox()).height - 48) <= 1, 'canonical empty chat silhouette is 48px');
    assert.equal(await draft.getAttribute('placeholder'), 'Message…');
    assert.equal(await root.getByText('One shared composer', { exact: true }).count(), 1);
    await button('New chat').click();
    await draft.fill('Unsent start draft');
    await choose('Atlas'); await draft.fill('Atlas private draft');
    await choose('Lyra'); await draft.fill('Lyra private draft');
    await page.goBack();
    await page.waitForFunction(() => location.hash.endsWith('/atlas-fixture'));
    assert.equal(await draft.inputValue(), 'Atlas private draft');
    await page.goBack();
    await page.waitForFunction(() => location.hash === '#fixture/new');
    assert.equal(await draft.inputValue(), 'Unsent start draft');
    await page.goForward();
    await page.waitForFunction(() => location.hash.endsWith('/atlas-fixture'));
    assert.equal(await draft.inputValue(), 'Atlas private draft');
    await button('Open Loadout').click();
    assert.equal(await shell.locator('.ui-shell-loadout').getByRole('heading', { name:'Atlas', exact:true }).count(), 1, 'composed Loadout has one title');
    assert.equal(await shell.locator('.loadout-panel').evaluate(e => getComputedStyle(e).overflowY), 'visible', 'outer frame owns one Loadout scroller');
    const instructions = root.getByRole('textbox', { name: 'Agent instructions', exact: true });
    await instructions.fill('Retain this agent instruction draft');
    await shell.locator('.ui-shell-loadout').getByRole('button',{name:'Close Loadout',exact:true}).click();
    await button('Open Loadout').click();
    assert.equal(await instructions.inputValue(), 'Retain this agent instruction draft');
    await choose('Lyra');
    assert.notEqual(await instructions.inputValue(), 'Retain this agent instruction draft');
    await choose('Atlas');
    assert.equal(await instructions.inputValue(), 'Retain this agent instruction draft');
    await shell.locator('.ui-shell-loadout').getByRole('button',{name:'Close Loadout',exact:true}).click();
    const needs = shell.locator('.ui-shell-request-row').first();
    await needs.click();
    await page.waitForFunction(() => document.activeElement?.id === 'request-1');
    const request = root.locator('#request-1');
    await request.getByRole('button', { name: 'Compact', exact: true }).click();
    await request.getByRole('textbox', { name: 'Answer: Anything else to keep in mind?', exact: true }).fill('Keep the reading position');
    await request.getByRole('button', { name: 'Submit answer', exact: true }).click();
    await page.waitForFunction(() => document.activeElement?.id === 'request-1');
    await page.waitForFunction(() => document.querySelector('.ui-shell-request-row')?.textContent.includes('1'));
    await needs.click();
    await page.waitForFunction(() => document.activeElement?.id === 'credential-1');
    await button('New chat').click();
    await page.locator('#composed-result').selectOption('create-fail');
    await draft.fill('Keep on create failure'); await button('Send').click();
    assert.equal(await draft.inputValue(), 'Keep on create failure');
    assert.equal(await shell.getAttribute('data-phase'), 'start');
    await page.locator('#composed-result').selectOption('send-fail');
    await button('Send').click();
    await page.waitForFunction(() => document.querySelector('.ui-shell').dataset.phase === 'chat');
    assert.equal(await draft.inputValue(), '');
    assert.equal(await root.getByRole('article', { name: 'Failed message', exact: true }).count(), 1);
    assert.equal(await button('Retry').count(), 0);
    await page.setViewportSize({ width: 720, height: 700 });
    await button('Open Loadout').click();
    const drawer = root.getByRole('dialog', { name: 'Loadout', exact: true }); await drawer.waitFor();
    await page.waitForFunction(() => document.activeElement?.closest('.ui-shell-loadout') !== null);
    assert.equal(await shell.locator('.ui-shell-product').evaluate(e => e.inert), true);
    await page.keyboard.press('Escape');
    await drawer.waitFor({ state: 'hidden' });
    assert.equal(await shell.locator('.ui-shell-product').evaluate(e => e.inert), false);
    // Probe settled geometry BEFORE locator actions can scroll clipped containers.
    const usable = async (locator, name, minimumWidth = 24) => {
      const box = await locator.evaluate(e => {
        const r = e.getBoundingClientRect(), frame = e.closest('.ui-shell').getBoundingClientRect();
        const hit = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
        return { x: r.x, y: r.y, right: r.right, bottom: r.bottom, width: r.width, height: r.height,
          frameTop: frame.top, frameBottom: frame.bottom, viewportWidth: innerWidth, viewportHeight: innerHeight,
          hit: !!hit && (hit === e || e.contains(hit)) };
      });
      assert.ok(box.width >= minimumWidth && box.height >= 24, `${name}: usable size ${JSON.stringify(box)}`);
      assert.ok(box.x >= 0 && box.right <= box.viewportWidth + 1 && box.y >= box.frameTop - 1 &&
        box.bottom <= Math.min(box.frameBottom, box.viewportHeight) + 1, `${name}: contained ${JSON.stringify(box)}`);
      assert.equal(box.hit, true, `${name}: actual center hit target ${JSON.stringify(box)}`);
    };
    const freshUrl = process.env.UI_COMPOSED_URL || 'http://127.0.0.1:8122/?ui-gallery=1&surface=composed';
    for (const size of [{ width: 1440, height: 1000 }, { width: 960, height: 720 },
      { width: 390, height: 700 }, { width: 320, height: 480 }]) {
      await page.setViewportSize(size);
      await page.goto(freshUrl);
      await root.waitFor();
      await stylesReady();
      await page.waitForTimeout(800);
      await usable(draft, `fresh input at ${size.width}`, 160);
      await usable(button('Send'), `fresh Send at ${size.width}`);
      await choose('Atlas');
      await page.waitForTimeout(800);
      await usable(draft, `navigated input at ${size.width}`, 160);
      await usable(button('Send'), `navigated Send at ${size.width}`);
      // zer0dot's clipped-card repro: the standalone 62dvh transcript plus a
      // jump row must not create a second scrolling ancestor in Shell.
      const history = shell.locator('.cv-transcript');
      const scrollBounds = await history.evaluate(e => {
        const slot = e.closest('.ui-shell-conversation'), root = e.closest('.cv-fill-parent');
        return {fill:root.classList.contains('cv-fill-parent'), history:e.clientHeight,
          rootHeight:root.clientHeight, slotHeight:slot.clientHeight,
          rootOverflow:root.scrollHeight-root.clientHeight, slotOverflow:slot.scrollHeight-slot.clientHeight,
          horizontal:e.scrollWidth-e.clientWidth};
      });
      assert.equal(scrollBounds.fill, true, 'composed history opts into its actual parent height');
      assert.ok(scrollBounds.history > 0 && scrollBounds.history <= scrollBounds.slotHeight + 1);
      assert.ok(scrollBounds.rootOverflow <= 1 && scrollBounds.slotOverflow <= 1,
        `one history scrollport; no second clipping ancestor at ${size.width}: ${JSON.stringify(scrollBounds)}`);
      assert.ok(scrollBounds.horizontal <= 1, 'cards do not create a horizontal scrollbar');
      // Enter reading mode first so the explicit Jump control has settled
      // before centering a target; Jump is an overlay and reserves no track.
      await history.evaluate(e => { e.scrollTop = 0; });
      await page.waitForTimeout(100);
      const submit = history.getByRole('button', {name:'Submit answer',exact:true});
      await submit.evaluate(e => e.scrollIntoView({block:'center'}));
      const hit = await submit.evaluate(e => {
        const r=e.getBoundingClientRect(), h=e.closest('.cv-transcript').getBoundingClientRect();
        const target=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
        return {hit:target===e||e.contains(target),top:r.top,bottom:r.bottom,hTop:h.top,hBottom:h.bottom};
      });
      assert.ok(hit.hit && hit.top >= hit.hTop-1 && hit.bottom <= hit.hBottom+1,
        `request controls reachable through the one history scroller BEFORE click at ${size.width}: ${JSON.stringify(hit)}`);
      assert.equal(await shell.locator('.ui-shell-conversation').evaluate(e => e.scrollTop), 0, 'no parent-scroll rescue');
      await root.locator('input[type="file"]').setInputFiles({ name: 'notes.txt', mimeType: 'text/plain', buffer: Buffer.from('Fixture notes') });
      await root.locator('.cv-attachments .cv-attachment').waitFor();
      await page.waitForTimeout(800);
      await usable(draft, `attachment input at ${size.width}`, 160);
      await usable(button('Send'), `attachment Send at ${size.width}`);
      await button('Send').click();
      await usable(button('Cancel'), `upload-wait cancellation at ${size.width}`);
      await button('Cancel').click();
      await draft.evaluate(e => { e.style.height = '180px'; });
      await page.waitForTimeout(800);
      await usable(draft, `resized textarea at ${size.width}`, 160);
      await usable(button('Send'), `resized Send at ${size.width}`);
    }
    assert.deepEqual(errors, []); assert.deepEqual(traffic, []);
    console.log('PASS composed seams: persistent composer, draft-safe history, per-agent Loadout, Needs-you count/destination, create/send failure, narrow focus, settled attachment/resize hit targets, usable fresh narrow input, isolation');
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
