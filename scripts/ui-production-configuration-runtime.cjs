// Compiled UI and real authenticated API; delayed ACKs retain actual responses.
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const {holdRealResponse} = require('./ui-held-response.cjs');
const {withResponse, withEvent} = require('./ui-observe-response.cjs');

module.exports.runConfiguration = async ({page, api, check, until, output}) => {
  const settings = () => page.locator('#settings-lane-dialog');
  const guard = () => page.locator('#production-settings-close');
  const open = async () => {
    if (!await settings().count()) await page.getByRole('button', {name: 'Open Settings', exact: true}).click();
    await settings().waitFor({state: 'visible'});
  };
  const category = async name => {
    const select = settings().locator('#settings-category');
    if (await select.isVisible()) await select.selectOption({label: name});
    else await settings().getByRole('button', {name, exact: true}).click();
    await until(() => settings().getByRole('heading', {name, exact: true}).count(), count => count === 1, name + ' category');
  };
  const close = async () => settings().getByRole('button', {name: 'Close Settings', exact: true}).click();
  const setRange = async (id, value) => page.locator(id).evaluate((input, value) => {
    input.value = String(value); input.dispatchEvent(new Event('input', {bubbles: true}));
  }, value);
  const originalUser = await api('GET', 'me');
  const originalCap = await api('GET', 'settings/dispatcher-cap');
  const originalDispatcher = await api('GET', 'dispatcher/status');
  let imports = 0;
  const trackImport = request => {
    if (request.method() === 'POST' && new URL(request.url()).pathname === '/api/v1/canvas/import') imports++;
  };
  page.on('request', trackImport);
  try {
    await open();
    await require('./ui-production-configuration-integrations.cjs').runIntegrationConfiguration({page, api, check, until, settings, open, category, close});
    await check('Settings search exposes actual controls, not deferred auth or retention', async () => {
      const search = settings().getByRole('searchbox', {name: 'Search settings controls'});
      await search.fill('font');
      await settings().getByRole('button', {name: 'Conversation display General', exact: true}).click();
      await page.locator('#production-font-scale').waitFor();
      await search.fill('password');
      await until(() => settings().innerText(), text => text.includes('No matching controls'), 'no deferred password control');
      await search.fill('');
    });
    await check('browser display and streaming preferences persist through reload', async () => {
      await category('General');
      await setRange('#production-font-scale', 125);
      await setRange('#production-history-batch', 40);
      await setRange('#production-typewriter-rate', 320);
      await setRange('#production-typewriter-drain', 35);
      await page.locator('#production-typewriter').uncheck();
      await page.locator('#production-hotkey-hints').check();
      await until(() => page.evaluate(() => ({
        ui: JSON.parse(localStorage.getItem('saturn_settings_ui')),
        sim: JSON.parse(localStorage.getItem('saturn_settings_sim')),
      })), saved => saved.ui?.font_scale === 1.25 && saved.ui.show_hotkey_hints === true && saved.ui.typewriter_enabled === false &&
        saved.ui.typewriter_rate_cps === 320 && saved.ui.typewriter_drain_multiplier === 3.5 &&
        saved.sim?.params?.history_batch_size === 40, 'actual preference storage');
      await page.reload(); await page.locator('[data-production-ui="opt-in"]').waitFor();
      await open(); await category('General');
      assert.equal(await page.locator('#production-font-scale').inputValue(), '125');
      assert.equal(await page.locator('#production-history-batch').inputValue(), '40');
      assert.equal(await page.locator('#production-typewriter-rate').inputValue(), '320');
      assert.equal(await page.locator('#production-typewriter').isChecked(), false);
    });
    await check('account draft survives category navigation and close discard is target-local', async () => {
      await category('Account');
      await page.locator('#production-display-name').fill('Unapplied UI display name');
      await category('General'); await category('Account');
      assert.equal(await page.locator('#production-display-name').inputValue(), 'Unapplied UI display name');
      await close(); await guard().waitFor({state: 'visible'});
      await guard().getByRole('button', {name: 'Keep editing', exact: true}).click();
      assert.equal(await page.locator('#production-display-name').inputValue(), 'Unapplied UI display name');
      await close(); await guard().getByRole('button', {name: 'Discard and continue', exact: true}).click();
      await settings().waitFor({state: 'detached'});
      assert.equal((await api('GET', 'me')).display_name, originalUser.display_name);
      await open(); await category('Account');
      assert.equal(await page.locator('#production-display-name').inputValue(), originalUser.display_name);
    });
    await check('display-name save uses authenticated current user and reloads canonically', async () => {
      await page.locator('#production-display-name').fill('UI configuration tester');
      await settings().getByRole('button', {name: 'Save display name', exact: true}).click();
      await until(() => api('GET', 'me'), user => user.display_name === 'UI configuration tester', 'saved /me display name');
      await page.reload(); await page.locator('[data-production-ui="opt-in"]').waitFor();
      await open(); await category('Account');
      assert.equal(await page.locator('#production-display-name').inputValue(), 'UI configuration tester');
      await page.locator('#production-display-name').fill(originalUser.display_name);
      await settings().getByRole('button', {name: 'Save display name', exact: true}).click();
      await until(() => api('GET', 'me'), user => user.display_name === originalUser.display_name, 'display name restored');
    });
    await check('shortcut capture detects conflicts, cancels Escape and resets persisted bindings', async () => {
      await category('Keyboard shortcuts');
      const row = settings().locator('.ui-setting-row').filter({hasText: 'Toggle agent list'});
      await row.getByRole('button').click(); await page.keyboard.press('Control+e');
      await until(() => settings().innerText(), text => text.includes('Already bound to Open agent launcher'), 'key conflict surfaced');
      await page.keyboard.press('Alt+Shift+k');
      await until(() => row.innerText(), text => text.includes('Alt + Shift + K'), 'new key captured');
      await row.getByRole('button').click(); await page.keyboard.press('Escape');
      assert(await settings().isVisible());
      assert(!(await row.innerText()).includes('Press a key'));
      await settings().getByRole('button', {name: 'Reset all shortcuts to defaults', exact: true}).click();
      await until(() => row.innerText(), text => text.includes('N'), 'shortcut reset');
    });
    await check('runtime cap pending blocks discard and successful settle never silently closes', async () => {
      await category('Runtime & data');
      const cap = page.locator('#production-concurrency-cap');
      await until(() => cap.isEnabled(), Boolean, 'cap hydrated');
      const value = originalCap.value === 3 ? 4 : 3;
      const delayed = await holdRealResponse(page, '**/api/v1/settings/dispatcher-cap', request => request.method() === 'POST');
      try {
        await cap.fill(String(value));
        await settings().getByRole('button', {name: 'Save concurrency cap', exact: true}).click();
        await until(() => api('GET', 'settings/dispatcher-cap'), cap => cap.value === value, 'actual cap write before delayed ACK');
        await close(); await guard().waitFor({state: 'visible'});
        assert(await guard().getByRole('button', {name: 'Discard and continue', exact: true}).isDisabled());
      } finally { await delayed.release(); }
      await guard().waitFor({state: 'detached'});
      assert(await settings().isVisible(), 'settling does not consent to an earlier close');
      await settings().getByRole('button', {name: 'Reset concurrency cap', exact: true}).click();
      await until(() => cap.inputValue(), value => value === String(originalCap.config_default), 'canonical reset cap');
      assert.equal((await api('GET', 'settings/dispatcher-cap')).value, originalCap.config_default);
    });
    await check('delayed pre-write dispatcher polls cannot undo Pause or Resume ACKs', async () => {
      await category('Runtime & data');
      for (let turn = 0; turn < 2; turn++) {
        const before = await api('GET', 'dispatcher/status');
        const delayed = await holdRealResponse(page, '**/api/v1/dispatcher/status', request => request.method() === 'GET');
        try {
          await settings().getByRole('button', {name: 'Refresh runtime', exact: true}).click();
          await until(delayed.captured, Boolean, 'old dispatcher response held');
          const action = before.paused ? 'Resume dispatcher' : 'Pause dispatcher';
          const next = before.paused ? 'Pause dispatcher' : 'Resume dispatcher';
          await settings().getByRole('button', {name: action, exact: true}).click();
          await until(() => settings().getByRole('button', {name: next, exact: true}).isEnabled(), Boolean, 'canonical toggle ACK');
          await delayed.release();
          // Allow stale fetch completion, rather than merely checking before it lands.
          await page.waitForTimeout(150);
          assert.equal(await settings().getByRole('button', {name: next, exact: true}).isEnabled(), true);
          assert.equal((await api('GET', 'dispatcher/status')).paused, !before.paused);
        } finally { await delayed.release(); }
      }
    });
    await check('dispatcher pause and resume reconcile actual runtime state', async () => {
      await settings().getByRole('button', {name: 'Refresh runtime', exact: true}).click();
      const first = originalDispatcher.paused ? 'Resume dispatcher' : 'Pause dispatcher';
      const second = originalDispatcher.paused ? 'Pause dispatcher' : 'Resume dispatcher';
      await settings().getByRole('button', {name: first, exact: true}).click();
      await until(() => api('GET', 'dispatcher/status'), state => state.paused !== originalDispatcher.paused, 'dispatcher changed');
      await until(() => settings().getByRole('button', {name: second, exact: true}).isEnabled(), Boolean, 'dispatcher canonical refresh');
      await settings().getByRole('button', {name: second, exact: true}).click();
      await until(() => api('GET', 'dispatcher/status'), state => state.paused === originalDispatcher.paused, 'dispatcher restored');
    });
    await check('backup export downloads authenticated archive; import cancellation sends zero POSTs', async () => {
      const download = await withEvent(page, 'download', () => true,
        () => settings().getByRole('link', {name: 'Export canvas', exact: true}).click());
      assert.match(download.suggestedFilename(), /^saturn-canvas-\d{8}-\d{6}\.tar\.gz$/);
      const bytes = await fs.readFile(await download.path());
      assert(bytes.length > 100); assert.equal(bytes.readUInt16BE(0), 0x1f8b);
      const before = imports;
      page.once('dialog', dialog => dialog.dismiss());
      await page.locator('#production-canvas-import').setInputFiles({name: 'cancelled.tar.gz', mimeType: 'application/gzip', buffer: Buffer.from('not an archive')});
      await page.waitForTimeout(100);
      assert.equal(imports, before);
    });
    await check('invalid import reports real backend rejection and releases pending state', async () => {
      page.once('dialog', dialog => dialog.accept());
      const rejected = await withResponse(page, response => new URL(response.url()).pathname === '/api/v1/canvas/import',
        () => page.locator('#production-canvas-import').setInputFiles({name: 'invalid.tar.gz', mimeType: 'application/gzip', buffer: Buffer.from('not a valid canvas archive')}));
      assert.equal(rejected.status(), 400);
      await until(() => settings().innerText(), text => text.includes('not a valid canvas export archive'), 'actual import error');
      assert(await settings().getByRole('button', {name: 'Import canvas', exact: true}).isEnabled());
    });
    await check('Settings narrow, zoom, reduced-motion, keyboard close and focus recovery', async () => {
      await page.setViewportSize({width: 390, height: 844});
      await page.emulateMedia({reducedMotion: 'reduce'});
      await page.evaluate(() => { document.body.style.zoom = '1.25'; });
      await category('General');
      const bounds = await settings().boundingBox(); assert(bounds && bounds.x >= -1 && bounds.width <= 391);
      await page.screenshot({path: path.join(output, 'configuration-narrow-zoom.png')});
      await page.keyboard.press('Escape'); await settings().waitFor({state: 'detached'});
      await page.evaluate(() => { document.body.style.zoom = ''; });
      await page.setViewportSize({width: 1440, height: 1000});
      await open(); await close(); await settings().waitFor({state: 'detached'});
      assert.equal(await page.evaluate(() => document.activeElement?.getAttribute('aria-label') || document.activeElement?.textContent), 'Open Settings');
    });
    await require('./ui-production-configuration-management.cjs').runManagementConfiguration({page, api, check, until, settings, open, category, close, output});
    await check('Sign out guards unapplied settings and clears only the authenticated session', async () => {
      await open(); await category('Account');
      await page.locator('#production-display-name').fill('Kept until sign-out consent');
      await settings().getByRole('button', {name: 'Sign out', exact: true}).click();
      await guard().waitFor({state: 'visible'});
      await guard().getByRole('button', {name: 'Keep editing', exact: true}).click();
      assert.equal((await api('GET', 'me')).id, originalUser.id);
      assert.equal(await page.locator('#production-display-name').inputValue(), 'Kept until sign-out consent');
      await settings().getByRole('button', {name: 'Sign out', exact: true}).click();
      const loggedOut = await withResponse(page, response => new URL(response.url()).pathname === '/api/v1/logout',
        () => guard().getByRole('button', {name: 'Discard and continue', exact: true}).click());
      assert(loggedOut.ok());
      await page.locator('[data-production-ui="opt-in"]').waitFor({state: 'detached'});
      assert.equal((await page.request.get(new URL('/api/v1/me', page.url()).href)).status(), 401);
      await api('POST', 'login', {display_name: originalUser.display_name, existing: true});
      await page.reload(); await page.locator('[data-production-ui="opt-in"]').waitFor();
    });

  } finally {
    page.off('request', trackImport);
    await api('POST', 'login', {display_name: originalUser.display_name, existing: true});
    await page.evaluate(() => { document.body.style.zoom = ''; }).catch(() => {});
    await page.setViewportSize({width: 1440, height: 1000});
    await page.emulateMedia({reducedMotion: 'no-preference'});
    await api('POST', 'settings/dispatcher-cap', {value: originalCap.value});
    await api('PUT', 'me/display-name', {display_name: originalUser.display_name});
    const dispatcher = await api('GET', 'dispatcher/status');
    if (dispatcher.paused !== originalDispatcher.paused) await api('POST', originalDispatcher.paused ? 'dispatcher/pause' : 'dispatcher/resume');
  }
};
