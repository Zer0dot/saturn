// Compiled web,ui-production App against serve-ui-production-test.py only.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
assert(['127.0.0.1', 'localhost'].includes(base.hostname));

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    await context.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({ type: 'welcome', user_id: 'test-user', positions: [], users: [] }));
      socket.onMessage(() => {});
    });
    const control = async data => assert.equal((await context.request.post(
      new URL('/__test/control', base).href, { data })).status(), 200);
    const state = async () => (await context.request.get(new URL('/__test/state', base).href)).json();
    await control({ reset: true });
    const { agents } = await state();
    Object.assign(agents.atlas, { model: 'opus-x', skill_scout_model: 'mini-a' });
    await control({ agents });
    const page = await context.newPage(), errors = [];
    page.on('pageerror', error => errors.push(error.message));
    const panel = page.locator('.ui-shell-loadout');
    const advanced = panel.locator('[data-section="advanced"]');
    const field = id => panel.locator(`#production-loadout-atlas-${id}`);
    const effective = () => advanced.locator('.loadout-effective').allTextContents();
    const open = async () => {
      await page.goto(new URL('?ui-production=1', base).href);
      await page.locator('.ui-shell-agent-row[data-agent-id="atlas"]').first().click();
      await page.getByRole('button', { name: 'Open Loadout', exact: true }).click();
      await advanced.locator('.loadout-disclosure-toggle').click();
      await advanced.locator('select:enabled').first().waitFor();
      await advanced.getByText('Global model unavailable').first().waitFor({state: 'hidden'});
    };
    const apply = async expected => {
      await panel.getByRole('button', { name: 'Apply name, model and effort' }).click();
      await panel.locator('.loadout-panel > .ui-feedback', { hasText: 'Saved' }).waitFor();
      const writes = (await state()).requests.filter(r => r.method === 'PUT' && r.path === '/agents/atlas');
      assert.deepEqual(writes.at(-1).body, expected);
    };
    const globalModel = async (value, previous, kind = 'tool') => {
      await page.goto(new URL('?ui-production=1', base).href);
      await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
      const settings = page.locator('#settings-lane-dialog');
      await settings.locator('.ui-nav-button', { hasText: 'Runtime' }).click();
      const select = settings.locator(`#${kind}-scout-model:enabled`);
      assert.equal(await select.inputValue(), previous);
      await select.selectOption(value);
      const response = page.waitForResponse(r => r.url().endsWith(`/settings/scouts/${kind}/model`));
      await settings.getByRole('button', { name: new RegExp(`Save ${kind} Scout model`, 'i') }).click();
      assert.equal((await response).status(), 204);
      await settings.getByText('Saved', { exact: true }).first().waitFor();
      assert.equal((await state()).settings['/settings/scouts'][`${kind}_scout_model`], value || null);
    };
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'opus-x', 'haiku-flash']);
    await globalModel('', 'cheap', 'approval');
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'opus-x', 'opus-x']);
    await globalModel('cheap', '', 'approval');
    await globalModel('cheap', '');
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'haiku-flash', 'haiku-flash']);
    await field('tool-scout-mode').selectOption('tier');
    await field('tool-scout-tier').selectOption('normal');
    await field('tool-scout-effort').selectOption('high');
    await field('approval-scout-mode').selectOption('direct');
    await field('approval-scout-configuration').selectOption('test-model');
    await field('approval-scout-effort').selectOption('low');
    await apply({ tool_scout_model: 'normal', tool_scout_reasoning_effort: 'high',
      approval_scout_model: 'test-model', approval_scout_reasoning_effort: 'low' });
    await open();
    assert.equal(await field('tool-scout-tier').inputValue(), 'normal');
    assert.equal(await field('tool-scout-effort').inputValue(), 'high');
    assert.equal(await field('approval-scout-configuration').inputValue(), 'test-model');
    assert.equal(await field('approval-scout-effort').inputValue(), 'low');
    await field('tool-scout-mode').selectOption({ label: 'Global – inherited' });
    await field('approval-scout-effort').selectOption('inherit');
    await apply({ tool_scout_model: null, approval_scout_reasoning_effort: null });
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'haiku-flash', 'test-model']);
    await field('tool-scout-mode').selectOption({ label: 'Identical to chat' });
    await apply({ tool_scout_model: '@chat' });
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'opus-x', 'test-model']);
    assert.equal(await field('tool-scout-effort').inputValue(), 'high');
    await field('model-configuration').selectOption('mini-a');
    assert.deepEqual(await effective(), ['mini-a', 'mini-a', 'test-model']);
    await apply({ model: 'mini-a', model_tier: null });
    await field('tool-scout-mode').selectOption('default');
    await apply({ tool_scout_model: null });
    await globalModel('test-model', 'cheap');
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'test-model', 'test-model']);
    await globalModel('', 'test-model');
    await open();
    assert.deepEqual(await effective(), ['mini-a', 'mini-a', 'test-model']);
    assert.deepEqual(errors, []);
    assert.deepEqual((await state()).unexpected, []);
    console.log('PASS independent scout overrides, clear, reload and follow chat');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
