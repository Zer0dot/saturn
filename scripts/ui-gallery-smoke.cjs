const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

(async () => {
  const browser = await chromium.launch({
    headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}),
  });
  try {
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const runtimeTraffic = [], errors = [];
    page.on('request', r => {
      if (/\/api\/|\/ws(?:\?|$)/.test(r.url())) runtimeTraffic.push(r.url());
    });
    page.on('websocket', socket => {
      if (new URL(socket.url()).pathname !== '/_dioxus') runtimeTraffic.push(socket.url());
    });
    page.on('pageerror', error => errors.push(String(error)));
    const shots = process.env.UI_SCREENSHOTS;
    if (shots) fs.mkdirSync(shots, { recursive: true });
    const screenshot = async name => {
      if (shots) await page.screenshot({ path: path.join(shots, name + '.png') });
    };
    const button = name => page.getByRole('button', { name, exact: true });
    const dialog = page.getByRole('dialog', { name: 'Settings', exact: true });
    const instructions = () => button('Instructions').click();
    const editor = page.getByRole('textbox', { name: 'Canvas instructions', exact: true });
    const feedback = text => page.getByRole('status').filter({ hasText: text }).waitFor();
    const open = async () => {
      await button('Open Settings').click();
      await dialog.waitFor();
    };
    const close = async () => {
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'detached' });
      assert.equal(await button('Open Settings').evaluate(e => e === document.activeElement), true);
    };
    await page.goto(process.env.UI_GALLERY_URL || 'http://127.0.0.1:8117/?ui-gallery=1');
    await button('Open Settings').waitFor();
    await screenshot('ui-foundation-gallery');
    await open();
    const box = await dialog.boundingBox();
    assert.ok(Math.abs(box.x - (1440 - box.width) / 2) <= 1, 'dialog centered horizontally');
    assert.ok(Math.abs(box.y - (1000 - box.height) / 2) <= 1, 'dialog centered vertically');
    assert.ok(box.height >= 850, 'Settings uses available window height');
    assert.ok(box.width / box.height <= 1.2, 'Settings is more square on a tall desktop');
    for (let i = 0; i < 14; i++) {
      await page.keyboard.press(i < 7 ? 'Tab' : 'Shift+Tab');
      assert.equal(await page.evaluate(() => document.activeElement.closest('dialog') !== null), true);
    }
    await page.getByLabel('Reduce motion', { exact: true }).check();
    await feedback('Saved');
    await screenshot('ui-foundation-general');
    assert.equal(await page.getByText('Motion follows your system unless reduced. Alerts require browser permission.', { exact: true }).count(), 0);
    const navigationColors = await page.locator('.ui-settings-nav').evaluate(nav => {
      const brightness = selector => {
        const rgb = getComputedStyle(nav.querySelector(selector)).color.match(/\d+/g).map(Number);
        return rgb[0] * .2126 + rgb[1] * .7152 + rgb[2] * .0722;
      };
      return { heading: brightness('.ui-nav-group'), name: brightness('.ui-nav-button:not([aria-current="page"])') };
    });
    assert.ok(navigationColors.name > navigationColors.heading, 'clickable names brighter than headings');
    await page.mouse.click(box.x + box.width - 12, box.y + 100);
    assert.equal(await dialog.isVisible(), true, 'empty interior click does not close');
    await page.mouse.move(box.x + box.width - 12, box.y + 100);
    await page.mouse.down();
    await page.mouse.move(8, 8);
    await page.mouse.up();
    assert.equal(await dialog.isVisible(), true, 'inside-to-outside drag does not close');
    await page.mouse.move(8, 8);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width - 12, box.y + 100);
    await page.mouse.up();
    assert.equal(await dialog.isVisible(), true, 'outside-to-inside drag does not close');
    await page.mouse.click(8, 8, { button: 'right' });
    assert.equal(await dialog.isVisible(), true, 'right-click does not close');
    await page.mouse.click(8, 8);
    await dialog.waitFor({ state: 'detached' });
    assert.equal(await button('Open Settings').evaluate(e => e === document.activeElement), true);
    await open();
    await instructions();
    for (const size of [{ width: 1440, height: 1000 }, { width: 1100, height: 1000 },
      { width: 900, height: 900 }, { width: 1200, height: 760 }]) {
      await page.setViewportSize(size);
      const rect = await dialog.boundingBox();
      assert.ok(rect.y >= 12 && rect.y + rect.height <= size.height - 12 + 1, 'Settings retains modest viewport margins');
      assert.ok(rect.height >= Math.min(900, size.height - 48) - 1, 'height is not capped by short content');
      assert.equal(await page.locator('.ui-settings-content').evaluate(e => e.scrollHeight <= e.clientHeight), true,
        'representative Instructions content fits without a needless scrollbar');
    }
    await page.setViewportSize({ width: 1440, height: 1000 });
    await screenshot('ui-foundation-instructions-tall');
    await editor.evaluate(e => { e.style.height = '1300px'; });
    assert.equal(await page.locator('.ui-settings-content').evaluate(e => e.scrollHeight > e.clientHeight), true,
      'genuinely tall content still scrolls inside Settings');
    assert.equal(await dialog.evaluate(e => e.scrollHeight <= e.clientHeight), true, 'outer dialog does not overflow');
    await button('Apply').scrollIntoViewIfNeeded();
    await editor.evaluate(e => { e.style.removeProperty('height'); });
    await page.locator('.ui-settings-content').evaluate(e => { e.scrollTop = 0; });
    assert.equal(await button('Apply').isDisabled(), true);
    await editor.fill('A staged draft');
    await button('General').click();
    await instructions();
    assert.equal(await editor.inputValue(), 'A staged draft');
    await page.mouse.click(8, 8);
    await page.getByRole('group', { name: 'Unsaved changes' }).waitFor();
    assert.equal(await editor.inputValue(), 'A staged draft', 'outside close preserves dirty draft');
    await button('Keep editing').click();
    const guard = page.getByRole('group', { name: 'Unsaved changes' });
    await page.keyboard.press('Escape');
    await guard.waitFor();
    await button('Reset').click();
    await guard.waitFor({ state: 'detached' });
    assert.equal(await button('Apply').isDisabled(), true, 'Reset clears draft and close warning');
    const resetBaseline = await editor.inputValue();
    await editor.fill('A new draft after Reset');
    assert.equal(await guard.count(), 0, 'old close request does not resurface for a new draft');
    await page.keyboard.press('Escape');
    await guard.waitFor();
    await editor.fill(resetBaseline);
    await guard.waitFor({ state: 'detached' });
    assert.equal(await button('Apply').isDisabled(), true, 'manual revert clears close warning');
    await editor.fill('A staged draft');
    assert.equal(await guard.count(), 0);
    await button('Apply').click();
    await button('Close Settings').click();
    await guard.waitFor();
    assert.equal(await button('Discard and close').isDisabled(), true, 'in-flight draft cannot be discarded');
    await feedback('Saved');
    await guard.waitFor({ state: 'detached' });
    assert.equal(await dialog.isVisible(), true, 'save clears unnecessary guard without discarding');
    assert.equal(await editor.inputValue(), 'A staged draft');
    assert.equal(await button('Apply').isDisabled(), true);
    await editor.fill('Next draft after successful save');
    assert.equal(await guard.count(), 0, 'successful save also consumes old close request');
    await button('Reset').click();
    await close();
    await page.getByLabel('Save result', { exact: true }).selectOption('failure');
    await open();
    await instructions();
    await editor.fill('Keep on failure');
    await button('Apply').click();
    await button('Close Settings').click();
    await guard.waitFor();
    assert.equal(await button('Discard and close').isDisabled(), true);
    await feedback("Couldn't save. Draft kept.");
    assert.equal(await guard.isVisible(), true, 'failed save keeps dirty-close protection');
    assert.equal(await button('Discard and close').isDisabled(), false);
    assert.equal(await editor.inputValue(), 'Keep on failure');
    await screenshot('ui-foundation-instructions-failure');
    await button('Reset').click();
    await close();
    await page.getByLabel('Save result', { exact: true }).selectOption('conflict');
    await open();
    await instructions();
    await editor.fill('Keep on conflict');
    await button('Apply').click();
    await button('Close Settings').click();
    await guard.waitFor();
    assert.equal(await button('Discard and close').isDisabled(), true);
    await feedback('Changed elsewhere. Draft kept.');
    assert.equal(await guard.isVisible(), true, 'conflict keeps dirty-close protection');
    assert.equal(await button('Discard and close').isDisabled(), false);
    assert.equal(await editor.inputValue(), 'Keep on conflict');
    assert.equal(await button('Apply').isDisabled(), true);
    await button('Reset').click();
    assert.equal(await editor.inputValue(), 'Shared guidance changed on another device.');
    await close();
    await page.getByLabel('Read-only member', { exact: true }).check();
    await open();
    await instructions();
    assert.equal(await editor.isEditable(), false);
    assert.equal(await button('Apply').isDisabled(), true);
    await close();
    await page.getByLabel('Read-only member', { exact: true }).uncheck();
    await page.locator('#fixture-load').selectOption('loading');
    await open();
    await instructions();
    await feedback('Loading instructions');
    await close();
    await page.locator('#fixture-load').selectOption('error');
    await open();
    await instructions();
    await feedback('Instructions unavailable');
    await close();
    await page.locator('#fixture-load').selectOption('ready');
    await page.setViewportSize({ width: 390, height: 700 });
    await open();
    await instructions();
    await screenshot('ui-foundation-narrow');
    for (const size of [{ width: 390, height: 700 }, { width: 640, height: 450 }, { width: 320, height: 480 }]) {
      await page.setViewportSize(size);
      const rect = await dialog.boundingBox();
      assert.ok(rect.x >= 0 && rect.x + rect.width <= size.width + 1, 'dialog fits width');
      assert.ok(rect.y >= 0 && rect.y + rect.height <= size.height + 1, 'dialog fits height');
      assert.equal(await dialog.evaluate(e => e.scrollWidth <= e.clientWidth), true, 'no horizontal overflow');
      await button('Apply').scrollIntoViewIfNeeded();
      assert.equal(await button('Apply').isVisible(), true);
    }
    await editor.fill('Dirty at narrow width');
    await page.keyboard.press('Escape');
    await button('Discard and close').click();
    await dialog.waitFor({ state: 'detached' });
    await page.emulateMedia({ reducedMotion: 'reduce' });
    assert.match(await page.locator('.saturn-ui').first().evaluate(e => getComputedStyle(e).getPropertyValue('--ui-fast').trim()), /^0(?:ms|s)$/);
    const touchPage = await browser.newPage({ viewport: { width: 390, height: 700 }, hasTouch: true });
    touchPage.on('pageerror', error => errors.push(String(error)));
    touchPage.on('request', r => {
      if (/\/api\/|\/ws(?:\?|$)/.test(r.url())) runtimeTraffic.push(r.url());
    });
    touchPage.on('websocket', socket => runtimeTraffic.push(socket.url()));
    await touchPage.goto(process.env.UI_GALLERY_URL || 'http://127.0.0.1:8117/?ui-gallery=1');
    await touchPage.getByRole('button', { name: 'Open Settings', exact: true }).tap();
    await touchPage.getByRole('dialog', { name: 'Settings', exact: true }).waitFor();
    await touchPage.touchscreen.tap(8, 8);
    await touchPage.getByRole('dialog', { name: 'Settings', exact: true }).waitFor({ state: 'detached' });
    await touchPage.close();
    assert.deepEqual(runtimeTraffic, [], 'no runtime/API/SSE/WebSocket traffic');
    assert.deepEqual(errors, [], 'no browser exceptions');
    console.log(JSON.stringify({ result: 'pass', runtimeTraffic, errors,
      checks: ['modal centering/focus/Escape/return/outside-click and drag guard', 'no filler and brighter clickable navigation', 'tall square Settings/content-fit and true-overflow scrolling', 'staging/no-op/guard/category continuity',
        'success/failure/conflict/reset', 'read-only/loading/unavailable',
        '390/640/320px width and short viewport', 'OS reduced motion', 'fixture network isolation'] }, null, 2));
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
