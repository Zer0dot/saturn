'use strict';
// Real compiled App/CSS with loopback REST/SSE fixtures; no live runtime.
// NODE_PATH must provide playwright-core and pngjs (npm registry packages).
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const {chromium} = require('playwright-core');
const {PNG} = require('pngjs');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
assert(['127.0.0.1', 'localhost'].includes(base.hostname), 'loopback fixtures only');
const output = process.env.UI_AVATAR_OUTPUT;
const cases = [
  ['atlas', 'Atlas', null, 'executing', 'portrait', 31],
  ['juniper', 'Juniper', 'atlas', 'idle', 'landscape', 26],
  ['cedar', 'Cedar', 'juniper', 'idle', 'portrait', 22],
  ['iris', 'Iris', null, 'idle', null, 31],
  ['sage', 'Sage', 'juniper', 'executing', null, 22],
];
function photo(portrait) {
  const width = portrait ? 60 : 180, height = portrait ? 180 : 60;
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}">
    <rect width="${width}" height="${height}" fill="#ff0000"/>
    <rect x="${portrait ? 0 : 60}" y="${portrait ? 60 : 0}" width="60" height="60" fill="#00ff00"/>
    <rect x="${portrait ? 0 : 120}" y="${portrait ? 120 : 0}" width="60" height="60" fill="#0000ff"/>
  </svg>`;
}
async function measure(avatar) {
  return avatar.evaluate(node => {
    const box = element => {
      const r = element.getBoundingClientRect();
      return {x:r.x, y:r.y, width:r.width, height:r.height};
    };
    const image = node.querySelector('img'), css = image && getComputedStyle(image);
    return {wrapper:box(node), layout:{width:node.offsetWidth, height:node.offsetHeight},
      radius:getComputedStyle(node).borderRadius,
      image:image && {box:box(image), width:image.offsetWidth, height:image.offsetHeight,
        natural:[image.naturalWidth, image.naturalHeight], fit:css.objectFit, position:css.objectPosition},
      glyph:node.querySelector('.ui-shell-avatar-glyph')?.textContent,
      status:node.className,
      orbits:[...node.querySelectorAll('.ui-shell-exec-orbit')].map(n => getComputedStyle(n).opacity)};
  });
}
function verify(value, size, label, picture) {
  assert.equal(value.layout.width, size, `${label}: intended width`);
  assert.equal(value.layout.height, size, `${label}: intended height`);
  assert(Math.abs(value.wrapper.width-value.wrapper.height) < .1, `${label}: square wrapper`);
  assert.equal(value.radius, '50%', `${label}: round wrapper`);
  const working = value.status.includes('ui-shell-avatar-working');
  assert.equal(value.orbits.length, working ? 2 : 0, `${label}: only working avatars mount orbits`);
  assert(value.orbits.every(opacity => opacity === (working ? '1' : '0')), `${label}: status preserved`);
  if (picture) {
    assert(value.image, `${label}: photo loaded`);
    assert.notEqual(value.image.natural[0], value.image.natural[1], `${label}: non-square input`);
    assert.equal(value.image.width, size, `${label}: photo fills wrapper width`);
    assert.equal(value.image.height, size, `${label}: photo fills wrapper height`);
    assert(Math.abs(value.image.box.width-value.image.box.height) < .1, `${label}: square photo`);
    assert.equal(value.image.fit, 'cover', `${label}: cover crop`);
    assert.equal(value.image.position, '50% 50%', `${label}: centered crop`);
  } else {
    assert.equal(value.image, null, `${label}: initials stay initials`);
    assert(value.glyph, `${label}: initial visible`);
  }
}
(async () => {
  const browser = await chromium.launch({headless:true,
    ...(process.env.CHROMIUM_PATH ? {executablePath:process.env.CHROMIUM_PATH} : {})});
  const context = await browser.newContext({viewport:{width:1440,height:1000}, reducedMotion:'reduce'});
  const receipt = {measurements:[], crops:[], errors:[]};
  if (output) await fs.mkdir(output, {recursive:true});
  try {
    await context.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));
      socket.onMessage(() => {});
    });
    await context.route('**/api/v1/files/avatar-*.svg', route => route.fulfill({
      contentType:'image/svg+xml', body:photo(route.request().url().includes('portrait'))}));
    await context.addInitScript(() => localStorage.setItem('saturn_viz_tutorial_v2', JSON.stringify({completed:true})));
    const agents = Object.fromEntries(cases.map(([id,title,parent_id,status,picture]) => [id,
      {id,title,parent_id,status,role:'Fixture agent',workstream:null,system_prompt:null,model:null,
        avatar_path:picture ? `/data/uploads/avatar-${picture}.svg` : null}]));
    const work = {agents:cases.map(([id,name,,status]) => ({id,name,status})),
      edges:cases.slice(1).map(([id]) => ({callback_id:`wait-${id}`,from:'atlas',to:id,created_at:'2026-01-01T00:00:00Z'}))};
    const reset = await context.request.post(new URL('/__test/control',base).href,
      {data:{reset:true, agents, work}});
    assert.equal(reset.status(), 200);
    const page = await context.newPage();
    page.on('pageerror', error => receipt.errors.push(error.message));
    await page.goto(new URL('?ui-production=1',base).href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    const row = id => page.locator(`.ui-shell-tree button.ui-shell-agent-row[data-agent-id="${id}"]`);
    await row('atlas').click();
    await page.waitForFunction(() => [...document.querySelectorAll('.ui-shell-tree img')]
      .length === 3 && [...document.querySelectorAll('.ui-shell-tree img')].every(n => n.complete && n.naturalWidth > 0));
    const snapshot = async name => {
      for (const [id,,,,picture,size] of cases) {
        receipt.measurements.push({name:`${name}/${id}`, size, picture,
          value:await measure(row(id).locator('.ui-shell-avatar'))});
      }
      if (output) await page.screenshot({path:path.join(output,`${name}.png`)});
    };
    const selected = async id => {
      await row(id).click();
      assert.equal(await row(id).getAttribute('aria-current'), 'page');
      await page.locator(`.ui-conversation[data-conversation-id="production-history-${id}"]`).waitFor();
    };
    await snapshot('expanded');
    await selected('juniper');
    await snapshot('expanded-child-selected');
    const composer = () => page.locator('.ui-shell-composer').evaluate(el => {
      const { x, width } = el.getBoundingClientRect();
      return [x, width];
    });
    const expanded = await composer();
    await page.getByRole('button',{name:'Collapse sidebar',exact:true}).click();
    await page.waitForFunction(() => document.querySelector('.ui-shell-sidebar').getBoundingClientRect().width === 46);
    await snapshot('rail');
    assert.deepEqual(await composer(), expanded, 'collapsing does not reflow the chat column');
    for (const [id] of cases) {
      assert.ok(await row(id).evaluate(el => {
        const rect = el.getBoundingClientRect();
        const avatar = el.querySelector('.ui-shell-avatar').getBoundingClientRect();
        return rect.width >= 40 && rect.height >= 40 && Math.abs(avatar.x + avatar.width / 2 - 23) <= .5
          && el.contains(document.elementFromPoint(23, rect.y + rect.height / 2));
      }), `${id}: centered avatar and clickable rail target`);
    }
    await selected('atlas');
    await snapshot('rail-root-selected');
    await page.locator('.work-map-node').first().waitFor();
    for (const [id,title,,,picture] of cases) {
      const node = page.locator('.work-map-node').filter({hasText:title});
      const avatar = node.locator('.ui-shell-avatar');
      receipt.measurements.push({name:`map/${id}`,size:24,picture,value:await measure(avatar)});
      if (picture) {
        const image = avatar.locator('img');
        const bytes = await image.screenshot();
        const png = PNG.sync.read(bytes);
        // The execution orbit intentionally overlays the lower rim.
        const samples = [[.5,.5],[.25,.5],[.75,.5],[.5,.25],[.5,.55]].map(([x,y]) => {
          const offset = (Math.floor(y*png.height)*png.width+Math.floor(x*png.width))*4;
          return [...png.data.subarray(offset,offset+3)];
        });
        receipt.crops.push({id,picture,samples});
      }
    }
    if (output) await page.screenshot({path:path.join(output,'work-map.png')});
    await page.locator('.work-map-node').filter({hasText:'Juniper'}).click();
    assert.equal(await row('juniper').getAttribute('aria-current'), 'page');
    await page.setViewportSize({width:390,height:1000});
    await snapshot('narrow-rail');
    await page.getByRole('button',{name:'Expand sidebar',exact:true}).click();
    await page.waitForFunction(() => document.querySelector('.ui-shell-sidebar').getBoundingClientRect().width === 280);
    await snapshot('narrow-expanded');
    // Measure on the collapse mutation, not after Playwright waits for motion to settle.
    await page.emulateMedia({reducedMotion:'no-preference'});
    await row('atlas').evaluate(button => {
      const panel = button.closest('.ui-shell-sidebar');
      const toggle = panel.querySelector('.ui-shell-collapse');
      const observer = new MutationObserver(() => {
        if (toggle.getAttribute('aria-expanded') !== 'false') return;
        observer.disconnect();
        window.widthOnPick = panel.getBoundingClientRect().width;
      });
      observer.observe(toggle, {attributes:true, attributeFilter:['aria-expanded']});
    });
    await row('atlas').click();
    const closed = await page.waitForFunction(() => window.widthOnPick);
    assert.equal(await closed.jsonValue(), 46, 'compact agent pick snaps to the rail even with motion enabled');
    for (const {name,size,picture,value} of receipt.measurements) verify(value,size,name,picture);
    for (const crop of receipt.crops) assert(crop.samples.every(([r,g,b]) => r < 40 && g > 200 && b < 40),
      `${crop.id}: center-cover paints green middle of ${crop.picture}, not red/blue ends`);
    assert.deepEqual(receipt.errors, [], 'no uncaught browser errors');
    console.log(`PASS: ${receipt.measurements.length} actual production avatar boxes, ${receipt.crops.length} center-crop pixel checks, sidebar/Work-map navigation`);
  } catch (error) {
    receipt.failure = error.message;
    throw error;
  } finally {
    if (output) await fs.writeFile(path.join(output,'geometry.json'),JSON.stringify(receipt,null,2));
    await context.close();
    await browser.close();
  }
})().catch(error => {console.error(error); process.exitCode = 1;});
