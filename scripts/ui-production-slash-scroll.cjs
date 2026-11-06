'use strict';
// Compiled App against serve-ui-production-test.py: keyboard selection in an
// overflowing slash shelf must stay fully inside the scrollport.
const assert = require('node:assert/strict');
const {chromium} = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
assert(['127.0.0.1','localhost'].includes(base.hostname));
const names = Array.from({length:12}, (_, i) => `skill-${String(i).padStart(2,'0')}`);
(async () => {
  const browser = await chromium.launch({headless:true});
  const context = await browser.newContext({viewport:{width:1440,height:900}});
  await context.routeWebSocket('**/ws', socket => {
    socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));
    socket.onMessage(() => {});
  });
  const page = await context.newPage(), errors = [];
  page.on('pageerror', error => errors.push(error.message));
  try {
    const skills = Object.fromEntries(names.map(name => [name,{name,description:'Synthetic '+name,body:'b',files:[]}]));
    await context.request.post(new URL('/__test/control',base).href,{data:{reset:true,skills,attached_skills:{atlas:names}}});
    await page.goto(new URL('?ui-production=1',base).href);
    await page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().click();
    await page.waitForTimeout(750);
    const input = page.locator('textarea.cv-composer-text');
    await input.fill('/');
    const total = names.length + 1;
    await page.waitForFunction(n => document.querySelectorAll('.cv-command').length === n, total);
    const view = () => page.evaluate(() => {
      const list = document.querySelector('.cv-command-options'), row = list.querySelector('[aria-selected=true]');
      const l = list.getBoundingClientRect(), r = row.getBoundingClientRect();
      return {index:[...list.children].indexOf(row), visible:r.top >= l.top - 0.01 && r.bottom <= l.bottom + 0.01,
        overflow:list.scrollHeight > list.clientHeight, scrollTop:list.scrollTop, max:list.scrollHeight - list.clientHeight};
    });
    const settle = () => page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
    await settle();
    let v = await view();
    assert(v.overflow, 'fixture overflows shelf');
    assert.equal(v.index, total - 1); assert(v.visible, 'default bottom row visible on open');
    for (let step = 1; step < total; step++) {
      await input.press('ArrowUp'); await settle(); v = await view();
      assert.equal(v.index, total - 1 - step);
      assert(v.visible, `ArrowUp step ${step}: selected row ${v.index} visible`);
    }
    assert.equal(v.scrollTop, 0, 'top row reached');
    await input.press('ArrowUp'); await settle(); v = await view();
    assert.equal(v.index, total - 1); assert(v.visible, 'wrap to bottom visible');
    await input.press('ArrowDown'); await settle(); v = await view();
    assert.equal(v.index, 0); assert(v.visible, 'wrap to top visible');
    for (let step = 1; step < total; step++) {
      await input.press('ArrowDown'); await settle(); v = await view();
      assert.equal(v.index, step); assert(v.visible, `ArrowDown step ${step}: selected row ${v.index} visible`);
    }
    // Hover never changes keyboard selection, so it must not scroll the shelf.
    const before = v.scrollTop;
    await page.locator('.cv-command').nth(Math.max(0, total - 4)).hover(); await settle();
    await page.mouse.move(700, 300); await settle();
    assert.equal((await view()).scrollTop, before, 'pointer hover does not scroll');
    assert.deepEqual(errors, []);
    console.log('PASS: slash shelf keeps keyboard selection fully visible, including wrap-around');
  } finally {
    await context.close(); await browser.close();
  }
})().catch(error => {console.error(error); process.exitCode = 1;});
