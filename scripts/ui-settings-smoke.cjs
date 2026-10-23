const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');

(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  try {
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const errors = [], traffic = [];
    page.on('pageerror', error => errors.push(String(error)));
    page.on('request', request => {
      if (/\/api\/|\/ws(?:\?|$)|\/events(?:\?|$)/.test(request.url())) traffic.push(request.url());
    });
    page.on('websocket', socket => {
      if (new URL(socket.url()).pathname !== '/_dioxus') traffic.push(socket.url());
    });
    await page.goto(process.env.UI_GALLERY_URL || 'http://127.0.0.1:8117/?ui-gallery=1&surface=settings');
    const preview = page.locator('.settings-preview');
    const dialog = page.locator('#settings-lane-dialog');
    const button = name => dialog.getByRole('button', { name, exact: true });
    const navigate = async name => {
      if (await dialog.locator('#settings-category').isVisible()) {
        await dialog.locator('#settings-category').selectOption({ label: name });
      } else { await button(name).click(); }
    };
    const open = () => preview.getByRole('button', { name: 'Open Settings lane', exact: true }).click();
    const shot = async name => {
      if (!process.env.UI_SCREENSHOTS) return;
      fs.mkdirSync(process.env.UI_SCREENSHOTS, { recursive: true });
      await page.screenshot({ path: path.join(process.env.UI_SCREENSHOTS, name + '.png') });
    };
    await open();
    await dialog.waitFor();
    assert.equal(await dialog.locator('h2').textContent(), 'General');
    assert.equal(await dialog.locator('.settings-wide-nav button').count(), 11);
    assert.equal(await page.evaluate(() => document.activeElement.closest('dialog').id), 'settings-lane-dialog');
    await dialog.getByRole('searchbox', { name: 'Search settings controls' }).fill('compaction');
    await dialog.locator('.settings-search-result').filter({ hasText: 'Model context' }).click();
    assert.equal(await dialog.locator('#settings-context').evaluate(node => node.classList.contains('settings-highlight')), true);
    assert.equal(await dialog.locator('h2').textContent(), 'Models & providers');
    await navigate('Instructions');
    const editor = dialog.getByRole('textbox', { name: 'Canvas addendum', exact: true });
    const original = await editor.inputValue();
    await editor.fill('An unapplied fixture draft');
    await navigate('General');
    await navigate('Instructions');
    assert.equal(await editor.inputValue(), 'An unapplied fixture draft');
    await page.keyboard.press('Escape');
    await dialog.getByText('Unapplied changes', { exact: true }).waitFor();
    await editor.fill(original);
    assert.equal(await dialog.getByText('Unapplied changes', { exact: true }).count(), 0);
    await editor.fill('A second draft');
    assert.equal(await dialog.getByText('Unapplied changes', { exact: true }).count(), 0);
    await button('Apply').click();
    await dialog.getByRole('status').filter({ hasText: 'Saved' }).waitFor();
    assert.equal(await button('Apply').isDisabled(), true);
    await shot('settings-instructions');
    for (const category of ['Account', 'Keyboard shortcuts', 'Users & access', 'Models & providers',
      'Connections', 'Integrations', 'Skills', 'Generated tools', 'Runtime & data']) {
      await navigate(category);
      assert.equal(await dialog.locator('h2').textContent(), category);
      assert.equal(await dialog.evaluate(node => node.scrollWidth <= node.clientWidth), true);
    }
    await button('Stop all…').click();
    const confirm = page.locator('#settings-confirmation');
    assert.equal(await confirm.getByRole('button', { name: 'Confirm', exact: true }).isDisabled(), true);
    await confirm.getByRole('checkbox', { name: 'I confirm this impact' }).check();
    await confirm.getByRole('button', { name: 'Confirm', exact: true }).click();
    await button('Resume').waitFor();
    await navigate('Generated tools');
    await dialog.getByText('Not available on this backend', { exact: true }).waitFor();
    assert.equal(await dialog.getByText('0 tools', { exact: true }).count(), 0);
    await navigate('Skills');
    await dialog.locator('.settings-inventory-item').filter({ hasText: 'Example skill' }).click();
    await dialog.getByText('reference.md', { exact: true }).waitFor();
    await button('Open shared skill editor').click();
    await dialog.waitFor({ state: 'detached' });
    const fallback = preview.getByText('Gallery handoff · Shared editor', { exact: true });
    const sharedDialog = page.locator('dialog[open]:not(#settings-lane-dialog)');
    await Promise.race([fallback.waitFor(), sharedDialog.waitFor()]);
    if (await sharedDialog.isVisible()) {
      await page.keyboard.press('Escape');
      await sharedDialog.waitFor({ state: 'detached' });
    }
    await page.locator('#settings-fixture-role').selectOption('member');
    await open();
    await navigate('Users & access');
    assert.equal(await dialog.getByRole('button', { name: 'Create invitation link' }).count(), 0);
    await navigate('Instructions');
    assert.equal(await editor.evaluate(node => node.readOnly), true);
    assert.equal(await button('Apply').isDisabled(), true);
    await shot('settings-member');
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });
    await page.locator('#settings-fixture-role').selectOption('admin');
    for (const viewport of [{ width: 390, height: 700 }, { width: 320, height: 480 }, { width: 640, height: 450 }]) {
      await page.setViewportSize(viewport);
      await open();
      await dialog.waitFor();
      await navigate('Instructions');
      assert.equal(await dialog.locator('#settings-category').isVisible(), true);
      const bounds = await dialog.boundingBox();
      assert.ok(bounds.x >= 0 && bounds.x + bounds.width <= viewport.width + 1);
      assert.ok(bounds.y >= 0 && bounds.y + bounds.height <= viewport.height + 1);
      assert.equal(await dialog.evaluate(node => node.scrollWidth <= node.clientWidth), true);
      await button('Apply').scrollIntoViewIfNeeded();
      await shot(`settings-${viewport.width}x${viewport.height}`);
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'detached' });
    }
    await page.setViewportSize({ width: 1440, height: 1000 });
    const fixtureButton = name => preview.getByRole('button', { name, exact: true });
    const guard = () => dialog.getByText('Unapplied changes', { exact: true });
    const pendingDraft = async text => {
      await page.locator('#settings-fixture-save').selectOption('saving');
      await open();
      await navigate('Instructions');
      await editor.fill(text);
      await button('Apply').click();
      await button('Applying…').waitFor();
      await page.keyboard.press('Escape');
      await guard().waitFor();
      assert.equal(await button('Discard & close').isDisabled(), true);
      assert.equal(await button('Reset').isDisabled(), true);
      await button('Discard & close').dispatchEvent('click');
      await button('Reset').dispatchEvent('click');
      assert.equal(await dialog.isVisible(), true);
      assert.equal(await editor.inputValue(), text);
      assert.equal(await editor.isDisabled(), true);
      assert.equal(await guard().isVisible(), true);
    };
    await pendingDraft('Pending save succeeds');
    await navigate('Account');
    const displayName = dialog.getByRole('textbox', { name: 'Display name', exact: true });
    const savedName = await displayName.inputValue();
    await displayName.fill('Independent draft');
    assert.equal(await button('Reset').isEnabled(), true);
    assert.equal(await button('Apply').isEnabled(), true);
    await button('Reset').click();
    assert.equal(await displayName.inputValue(), savedName);
    await displayName.fill('Independent save');
    await page.locator('#settings-fixture-save').evaluate(node => {
      node.value = 'success';
      node.dispatchEvent(new Event('change', { bubbles: true }));
    });
    await button('Apply').click();
    assert.equal(await displayName.inputValue(), 'Independent save');
    assert.equal(await button('Apply').isDisabled(), true);
    assert.equal(await button('Discard & close').isDisabled(), true);
    await navigate('Instructions');
    assert.equal(await editor.inputValue(), 'Pending save succeeds');
    assert.equal(await editor.isDisabled(), true);
    await fixtureButton('Complete pending save').dispatchEvent('click');
    await dialog.getByRole('status').filter({ hasText: 'Saved' }).waitFor();
    assert.equal(await guard().count(), 0);
    assert.equal(await editor.inputValue(), 'Pending save succeeds');
    assert.equal(await editor.isEnabled(), true);
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });
    await pendingDraft('Pending save fails');
    await fixtureButton('Fail pending save').dispatchEvent('click');
    await dialog.getByRole('status').filter({ hasText: 'Save failed. Draft kept.' }).waitFor();
    assert.equal(await editor.inputValue(), 'Pending save fails');
    assert.equal(await editor.isEnabled(), true);
    assert.equal(await guard().isVisible(), true);
    assert.equal(await button('Discard & close').isEnabled(), true);
    await button('Keep editing').click();
    assert.equal(await guard().count(), 0);
    await page.keyboard.press('Escape');
    await guard().waitFor();
    await button('Discard & close').click();
    await dialog.waitFor({ state: 'detached' });
    await page.locator('#settings-fixture-save').selectOption('success');
    await open();
    await navigate('Instructions');
    assert.equal(await editor.inputValue(), 'Pending save succeeds');
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'detached' });
    await page.emulateMedia({ reducedMotion: 'reduce' });
    assert.match(await preview.evaluate(node => getComputedStyle(node).getPropertyValue('--ui-fast').trim()), /^0(?:ms|s)$/);
    assert.deepEqual(traffic, [], 'no API/SSE/WebSocket traffic');
    assert.deepEqual(errors, [], 'no browser exceptions');
    console.log(JSON.stringify({ result: 'pass', checks: ['11 categories', 'controls-only search', 'draft guard coherence',
      'independent Apply', 'pending-save discard/target-reset lock, independent forms and success/failure settlement', 'member view', 'danger confirmation', 'shared editor handoff', 'generated backend unavailable',
      'narrow selector/scroll/focus', 'reduced motion', 'network isolation'], errors, traffic }, null, 2));
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
