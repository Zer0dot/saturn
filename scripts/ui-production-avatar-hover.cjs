'use strict';
// Focused real compiled App/CSS regression for #442. No gallery or live provider.
// Serve a dx open-auth web,ui-production build with serve-ui-production-test.py;
// run with NODE_PATH=<pinned playwright node_modules> node <this file>.
// Optional UI_AVATAR_OUTPUT saves computed-state evidence and screenshots.
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const {chromium} = require('playwright-core');
const {assertAvatarTarget} = require('./ui-production-avatar-target-runtime.cjs');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
assert(['127.0.0.1', 'localhost'].includes(base.hostname), 'fixture must be loopback only');

(async () => {
  const browser = await chromium.launch({headless:true,
    ...(process.env.CHROMIUM_PATH ? {executablePath:process.env.CHROMIUM_PATH} : {})});
  const context = await browser.newContext({viewport:{width:1440,height:900}});
  await context.routeWebSocket('**/ws', socket => {
    socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));
    socket.onMessage(() => {});
  });
  const page = await context.newPage(), errors = [], receipt = {};
  page.on('pageerror', error => errors.push(error.message));
  const output = process.env.UI_AVATAR_OUTPUT;
  if (output) await fs.mkdir(output, {recursive:true});
  try {
    assert.equal((await context.request.post(new URL('/__test/control',base).href,
      {data:{reset:true}})).status(), 200);
    // The default legacy card has no overlaid pencil; retain its native avatar
    // button and actual keyboard activation rather than changing that surface.
    await page.goto(base.href);
    await page.locator('#canvas').waitFor();
    await page.getByRole('button',{name:'Skip',exact:true}).click();
    await page.getByRole('button',{name:'Select agent Atlas',exact:true}).click();
    const legacy = page.locator('button[title="Set profile picture"]');
    await legacy.waitFor();
    assert.equal(await page.locator('.ui-shell-header-avatar-edit').count(), 0);
    await legacy.focus();
    await legacy.press('Enter');
    await page.locator('#avatar-editor-atlas').waitFor();
    await page.locator('#avatar-editor-atlas').getByRole('button',{name:'CANCEL',exact:true}).click();
    await page.locator('#avatar-editor-atlas').waitFor({state:'detached'});
    receipt.legacyKeyboardOpened = true;

    const url = new URL(base); url.searchParams.set('ui-production','1');
    await page.goto(url.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().click();
    const button = page.locator('.ui-shell-header-avatar-edit');
    await button.waitFor();
    receipt.resting = await assertAvatarTarget(page);
    await button.press('Enter');
    const dialog = page.locator('#avatar-modal-atlas');
    await dialog.waitFor();
    assert.equal(await dialog.evaluate(node => node.matches(':modal')), true,
      'keyboard Enter opens the actual native avatar dialog');
    await dialog.getByRole('button',{name:'CANCEL',exact:true}).click();
    await dialog.waitFor({state:'detached'});
    receipt.newUiKeyboardOpened = true;
    await page.locator('.cv-composer-text').focus();
    await page.mouse.move(0, 0);
    assert.equal(await button.evaluate(node => Number(getComputedStyle(node).opacity)), 0,
      'after closing and blurring the editor, pencil is hidden again');
    // An edge click still opens the editor: hiding the glyph must not shrink or
    // remove the original whole-avatar interaction target.
    await button.click({position:{x:5,y:16}});
    await dialog.waitFor();
    receipt.newUiPointerOpened = true;
    await dialog.getByRole('button',{name:'CANCEL',exact:true}).click();
    await dialog.waitFor({state:'detached'});
    await page.locator('.cv-composer-text').focus();
    await page.mouse.move(0, 0);
    receipt.errors = errors;
    assert.deepEqual(errors, [], 'no uncaught browser exceptions');
    if (output) await page.screenshot({path:path.join(output,'avatar-resting.png')});
    console.log('PASS: legacy edit + NewUI rest/hover/leave/keyboard/pointer controls');
  } catch (error) {
    receipt.failure = error.message;
    if (output) await page.screenshot({path:path.join(output,'avatar-failure.png')});
    throw error;
  } finally {
    if (output) await fs.writeFile(path.join(output,'avatar-hover.json'), JSON.stringify(receipt,null,2));
    await context.close();
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
