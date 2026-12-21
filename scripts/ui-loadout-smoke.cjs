const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const { holdRealResponse } = require('./ui-held-response.cjs');

async function shot(page, name) {
  if (process.env.UI_SCREENSHOTS) {
    fs.mkdirSync(process.env.UI_SCREENSHOTS, { recursive: true });
    await page.screenshot({ path: path.join(process.env.UI_SCREENSHOTS, name + '.png') });
  }
}

async function productionSaveSmoke(browser, url) {
  const base = new URL(url);
  assert.ok(['127.0.0.1', 'localhost'].includes(base.hostname), 'loopback test transport only');
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  await context.routeWebSocket('**/ws', socket => {
    socket.send(JSON.stringify({ type: 'welcome', user_id: 'test-user', positions: [], users: [] }));
    socket.onMessage(() => {});
  });
  const control = async data => assert.equal((await context.request.post(new URL('/__test/control', base).href, { data })).status(), 200);
  const state = async () => (await context.request.get(new URL('/__test/state', base).href)).json();
  const page = await context.newPage(), errors = [];
  page.on('pageerror', error => errors.push(error.message));
  const writePath = '/agents/atlas';
  const writeUrl = `**/api/v1${writePath}`;
  const isWrite = request => request.method() === 'PUT' && new URL(request.url()).pathname === `/api/v1${writePath}`;
  try {
    await control({ reset: true });
    base.searchParams.set('ui-production', '1');
    await page.goto(base.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().click();
    await page.getByRole('button', { name: 'Open Loadout', exact: true }).click();
    const drawer = page.locator('.ui-shell-loadout[data-open="true"]');
    const panel = drawer.getByRole('complementary', { name: 'Loadout', exact: true });
    const openSection = async id => {
      const toggle = panel.locator(`[data-section="${id}"] .loadout-disclosure-toggle`);
      if (await toggle.getAttribute('aria-expanded') === 'false') await toggle.click();
    };
    await openSection('agent');
    await openSection('model');
    const name = panel.getByRole('textbox', { name: 'Name', exact: true });
    const effort = panel.locator('[data-section="model"]').getByLabel('Reasoning effort', { exact: true });
    const configApply = panel.getByRole('button', { name: 'Apply name, model and effort', exact: true });
    await effort.selectOption('high');
    await configApply.scrollIntoViewIfNeeded();
    await page.evaluate(() => document.fonts.ready);
    await page.waitForFunction(() => !document.querySelector('.ui-shell').getAnimations({ subtree: true }).some(
      animation => animation instanceof CSSTransition && !['finished', 'idle'].includes(animation.playState)));
    await configApply.click({ trial: true });
    const save = await holdRealResponse(page, writeUrl, isWrite);
    try {
      await drawer.evaluate((node, { nameId, effortId }) => {
        const elements = {
          drawerHeader: node.querySelector('.ui-shell-loadout-heading'),
          agent: node.querySelector('[data-section="agent"]'),
          name: document.getElementById(nameId),
          model: node.querySelector('[data-section="model"]'),
          effort: document.getElementById(effortId),
          scroll: node.querySelector('.ui-shell-loadout-scroll'),
        };
        const selectors = Object.keys(elements);
        const panel = node.querySelector('.loadout-panel');
        const status = panel.querySelector(':scope > [role=status]');
        const bounds = target => {
          const { x, y, width, height } = target.getBoundingClientRect();
          return [x, y, width, height];
        };
        const samples = window.loadoutSaveSamples = [];
        const sample = () => {
          const header = panel.querySelector(':scope > .loadout-heading');
          samples.push({ at: performance.now(),
            status: status.textContent,
            header: header?.getClientRects().length ? header.textContent : null,
            positions: Object.fromEntries(selectors.map(key => [key, bounds(elements[key])])),
            scrollTop: elements.scroll.scrollTop,
          });
          window.loadoutSaveFrame = requestAnimationFrame(sample);
        };
        window.loadoutSaveFrame = requestAnimationFrame(sample);
      }, { nameId: await name.getAttribute('id'), effortId: await effort.getAttribute('id') });
      const observe = status => page.waitForFunction(text => window.loadoutSaveSamples.filter(frame => frame.status === text).length >= 3, status);
      await observe('Unapplied agent configuration changes');
      await shot(page, 'loadout-save-before');
      await Promise.all([page.waitForRequest(isWrite), configApply.click()]);
      await observe('Saving…');
      assert.equal(await configApply.getAttribute('aria-busy'), 'true');
      const saveName = panel.getByRole('button', { name: 'Save name', exact: true });
      assert.ok(await configApply.isDisabled() && await saveName.isDisabled() && await name.isDisabled() && await effort.isDisabled(), 'pending save locks edits and save actions');
      await configApply.evaluate(button => button.click());
      await shot(page, 'loadout-save-pending');
      await save.release();
      await observe('Saved');
      await panel.locator('.loadout-apply-footer[data-open="false"]').waitFor({ state: 'attached' });
      assert.ok(await effort.isEnabled());
      assert.equal(await effort.inputValue(), 'high', 'saved effort remains selected');
      await shot(page, 'loadout-save-after');
      const frames = await page.evaluate(() => {
        cancelAnimationFrame(window.loadoutSaveFrame);
        return window.loadoutSaveSamples;
      });
      if (process.env.UI_SCREENSHOTS) {
        fs.writeFileSync(path.join(process.env.UI_SCREENSHOTS, 'loadout-save-frames.json'), JSON.stringify(frames, null, 2));
      }
      for (const frame of frames) {
        assert.equal(frame.header, null, `${frame.status}: no transient row at the top of Loadout`);
        assert.deepEqual(frame.positions, frames[0].positions, `${frame.status}: stable drawer geometry`);
        assert.equal(frame.scrollTop, frames[0].scrollTop, `${frame.status}: stable drawer scroll`);
      }
      console.log(`PASS production Loadout: ${frames.length} frame samples, stable drawer and no transient header`);
    } finally { await save.release(); }

    await openSection('instructions');
    const instructions = panel.locator('[data-section="instructions"]');
    const guidance = instructions.getByRole('textbox', { name: 'Agent instructions', exact: true });
    const apply = instructions.getByRole('button', { name: 'Apply', exact: true });
    const status = instructions.getByRole('status');
    await guidance.fill('Keep this draft if saving fails.');
    await control({ fail_next: [{ request: `PUT ${writePath}` }] });
    await apply.click();
    await status.filter({ hasText: 'Save or canonical refresh failed. Draft kept; retry is safe.' }).waitFor();
    assert.equal(await status.getAttribute('aria-live'), 'polite');
    assert.equal(await guidance.inputValue(), 'Keep this draft if saving fails.');
    assert.ok(await apply.isEnabled(), 'failed draft is retryable');
    await shot(page, 'loadout-save-failure');
    await apply.click();
    await status.filter({ hasText: /^Saved$/ }).waitFor();
    const final = await state();
    assert.deepEqual(final.requests.filter(request => request.method === 'PUT' && request.path === writePath).map(request => request.body), [
      { reasoning_effort: 'high' }, { system_prompt: 'Keep this draft if saving fails.' }, { system_prompt: 'Keep this draft if saving fails.' },
    ]);
    assert.equal(final.agents.atlas.reasoning_effort, 'high');
    assert.equal(final.agents.atlas.system_prompt, 'Keep this draft if saving fails.');
    assert.deepEqual(final.unexpected, []);
    assert.deepEqual(errors, []);
    console.log('PASS production Loadout: actionable live-region failure, preserved draft and successful retry');
  } finally { await context.close(); }
}

(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  try {
    await productionSaveSmoke(browser, process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exit(1); });
