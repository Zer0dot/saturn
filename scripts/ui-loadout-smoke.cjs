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
    if (process.env.UI_PRODUCTION_URL) return await productionSaveSmoke(browser, process.env.UI_PRODUCTION_URL);
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const traffic = [], errors = [];
    page.on('request', r => { if (/\/api\/|\/ws(?:\?|$)/.test(r.url())) traffic.push(r.url()); });
    page.on('websocket', s => { if (new URL(s.url()).pathname !== '/_dioxus') traffic.push(s.url()); });
    page.on('pageerror', e => errors.push(String(e)));
    await page.goto(process.env.UI_LOADOUT_URL || process.env.UI_GALLERY_URL || 'http://127.0.0.1:8117/?ui-gallery=1&surface=loadout');
    if (!await page.getByRole('heading', { name: 'Loadout playground', exact: true }).count()) {
      await page.getByRole('button', { name: 'Loadout', exact: true }).click();
    }
    const fixture = page.getByRole('region', { name: 'Loadout fixture', exact: true });
    await fixture.waitFor();
    const panel = page.getByRole('complementary', { name: 'Loadout', exact: true });
    const button = name => page.getByRole('button', { name, exact: true });
    const instruction = page.getByRole('textbox', { name: 'Agent instructions', exact: true });
    const dialog = () => page.getByRole('dialog');
    const closeClean = async () => {
      await page.keyboard.press('Escape');
      await dialog().waitFor({ state: 'detached' });
    };
    assert.equal(await panel.getByRole('tab').count(), 0);
    assert.equal(await panel.getByText('Idle timeout', { exact: false }).count(), 0);
    assert.equal(await button('Apply').isDisabled(), true, 'clean instructions are noop');
    await instruction.fill('Atlas unsaved draft');
    await page.getByLabel('Fixture agent', { exact: true }).selectOption('lyra-fixture');
    assert.notEqual(await instruction.inputValue(), 'Atlas unsaved draft');
    await page.getByLabel('Fixture agent', { exact: true }).selectOption('atlas-fixture');
    assert.equal(await instruction.inputValue(), 'Atlas unsaved draft');
    await page.getByLabel('Fixture save outcome', { exact: true }).selectOption('failure');
    await button('Apply').click();
    await page.getByRole('status').filter({ hasText: 'Fixture save failed. Draft kept.' }).waitFor();
    assert.equal(await instruction.inputValue(), 'Atlas unsaved draft');
    await button('Reset').click();
    assert.equal(await button('Apply').isDisabled(), true);
    await page.getByLabel('Fixture save outcome', { exact: true }).selectOption('success');
    await button('Remove Research brief').click();
    await button('Add skills').click();
    await page.getByRole('textbox', { name: 'Search available items', exact: true }).fill('nonesuch');
    await page.getByText('No matching items', { exact: true }).waitFor();
    await page.getByRole('textbox', { name: 'Search available items', exact: true }).fill('Research');
    await button('Attach Research brief').click();
    await dialog().waitFor({ state: 'detached' });
    await button('Edit Research brief').click();
    await page.getByRole('textbox', { name: 'Main instructions', exact: true }).fill('Shared skill draft');
    await page.mouse.click(4, 4);
    await page.getByText('Discard unapplied changes?', { exact: true }).waitFor();
    await button('Keep editing').click();
    assert.equal(await page.getByRole('textbox', { name: 'Main instructions', exact: true }).inputValue(), 'Shared skill draft');
    await page.keyboard.press('Escape');
    await button('Discard changes').click();
    await dialog().waitFor({ state: 'detached' });
    assert.equal(await button('Edit Research brief').evaluate(e => e === document.activeElement), true);
    await button('Edit Research brief').click();
    await button('Add supporting file').click();
    await page.getByRole('textbox', { name: 'File 2 path', exact: true }).fill('../unsafe.md');
    await page.getByText('Supporting files: Use relative text-file paths; SKILL.md and _saturn.yaml are reserved.', { exact: true }).waitFor();
    assert.equal(await dialog().getByRole('button', { name: 'Apply', exact: true }).isDisabled(), true);
    await dialog().getByRole('button', { name: 'Reset', exact: true }).click();
    await closeClean();
    await page.getByLabel('Fixture save outcome', { exact: true }).selectOption('conflict');
    await button('Edit Research brief').click();
    await page.getByRole('textbox', { name: 'Main instructions', exact: true }).fill('Concurrent draft');
    await dialog().getByRole('button', { name: 'Apply', exact: true }).click();
    await page.getByRole('status').filter({ hasText: 'Changed elsewhere. Draft kept.' }).waitFor();
    assert.equal(await dialog().getByRole('button', { name: 'Apply', exact: true }).isDisabled(), true);
    await dialog().getByRole('button', { name: 'Reset', exact: true }).click();
    await closeClean();
    await page.getByLabel('Fixture save outcome', { exact: true }).selectOption('success');
    await button('Edit Example HTTP').click();
    assert.equal(await page.getByLabel('Authentication', { exact: true }).isDisabled(), true);
    await page.getByText('Credentials configured · write-only', { exact: true }).waitFor();
    assert.equal(await dialog().locator('input[type=password]').count(), 0);
    await page.getByLabel('Apply changes to', { exact: true }).selectOption('agent');
    await dialog().getByRole('button', { name: 'Apply', exact: true }).click();
    await closeClean();
    await panel.getByText('Independent variant · shared definition unchanged', { exact: true }).waitFor();
    assert.equal(await button('Remove Example HTTP').count(), 1, 'variant replaces attachment without duplicate delivery');
    await page.getByLabel('Fixture agent', { exact: true }).selectOption('lyra-fixture');
    assert.equal(await panel.getByText('Independent variant · shared definition unchanged', { exact: true }).count(), 0);
    await button('Edit Morning review').click();
    await page.getByLabel('Timing', { exact: true }).selectOption('repeat');
    await page.getByLabel('Timezone (IANA)', { exact: true }).waitFor();
    await page.getByLabel('Timing', { exact: true }).selectOption('cron');
    await page.getByLabel('UTC cron · six fields', { exact: true }).waitFor();
    await dialog().getByRole('button', { name: 'Reset', exact: true }).click();
    await closeClean();
    await button('Edit Example MCP').click();
    await page.getByText('MCP · stdio', { exact: true }).waitFor();
    await page.getByText('Pending credentials · not connected', { exact: true }).waitFor();
    await closeClean();
    await button('Edit Example watcher').click();
    await page.getByLabel('Interval seconds · 0 is continuous', { exact: true }).waitFor();
    await closeClean();
    await page.getByLabel('Fixture view', { exact: true }).selectOption('readonly');
    assert.equal(await instruction.isEditable(), false);
    assert.equal(await button('Add skills').isDisabled(), true);
    await page.getByLabel('Fixture view', { exact: true }).selectOption('ready');
    for (const motion of ['no-preference', 'reduce']) {
      await page.emulateMedia({ reducedMotion: motion });
      for (const width of [1440, 720, 390]) {
        await page.setViewportSize({ width, height: 1000 });
        await button('Edit Research brief').click();
        const box = await dialog().boundingBox();
        assert.ok(box.x >= 0 && box.x + box.width <= width + 1, 'editor fits viewport');
        for (let i = 0; i < 12; i++) {
          await page.keyboard.press(i < 6 ? 'Tab' : 'Shift+Tab');
          assert.equal(await page.evaluate(() => !!document.activeElement.closest('dialog')), true);
        }
        const ids = await page.locator('[id]').evaluateAll(nodes => nodes.map(e => e.id));
        assert.equal(ids.length, new Set(ids).size, 'unique IDs');
        await shot(page, `ui-loadout-${width}-${motion}`);
        await closeClean();
      }
    }
    assert.deepEqual(traffic, [], 'fixture must not call runtime');
    assert.deepEqual(errors, [], 'browser has no errors');
    console.log('PASS Loadout/shared editor browser smoke');
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exit(1); });
