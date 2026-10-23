const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  try {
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
    const shot = async name => {
      if (process.env.UI_SCREENSHOTS) {
        fs.mkdirSync(process.env.UI_SCREENSHOTS, { recursive: true });
        await page.screenshot({ path: path.join(process.env.UI_SCREENSHOTS, name + '.png') });
      }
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
        await shot(`ui-loadout-${width}-${motion}`);
        await closeClean();
      }
    }
    assert.deepEqual(traffic, [], 'fixture must not call runtime');
    assert.deepEqual(errors, [], 'browser has no errors');
    console.log('PASS Loadout/shared editor browser smoke');
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exit(1); });
