const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const {holdRealResponse} = require('./ui-held-response.cjs');

// Use the actual composed slots: the empty standalone fixture cannot establish
// attachment/textarea sizing. Check settled geometry/hits BEFORE any click.
async function exerciseComposed(browser, baseUrl, traffic, errors) {
  const url = new URL(baseUrl);
  url.searchParams.set('ui-gallery', '1');
  url.searchParams.set('surface', 'composed');
  const open = async (width, height) => {
    const page = await browser.newPage({ viewport: { width, height } });
    page.on('request', request => { if (/\/api\/|\/ws(?:\?|$)/.test(request.url())) traffic.push(request.url()); });
    page.on('websocket', socket => { if (new URL(socket.url()).pathname !== '/_dioxus') traffic.push(socket.url()); });
    page.on('pageerror', error => errors.push(String(error)));
    await page.goto(url.href);
    await page.locator('.ui-shell .cv-composer-text').waitFor();
    await page.waitForTimeout(800);
    return page;
  };
  const hit = async (locator, label) => {
    const result = await locator.evaluate(element => {
      const r = element.getBoundingClientRect();
      const found = document.elementFromPoint(r.left + r.width/2, r.top + r.height/2);
      return { rect:r.toJSON(), hit:found === element || element.contains(found) };
    });
    assert.ok(result.hit, `${label} center hit before click: ${JSON.stringify(result)}`);
    return result.rect;
  };
  const geometry = async (page, label, minInputWidth) => {
    const shell = page.locator('.ui-shell');
    const slot = shell.locator('[data-slot="composer"]');
    const r = await slot.evaluate(element => {
      const root = element.closest('.ui-shell');
      const history = root.querySelector('[data-slot="conversation"]');
      return { root:root.getBoundingClientRect().toJSON(), composer:element.getBoundingClientRect().toJSON(),
        history:history.getBoundingClientRect().toJSON(), same:element === window.__shellV2Composer,
        mainScroll:root.querySelector('.ui-shell-main').scrollTop, productScroll:root.querySelector('.ui-shell-product').scrollTop };
    });
    assert.ok(r.same, label + ': one unchanged composer DOM node');
    assert.ok(r.composer.left >= r.root.left && r.composer.right <= r.root.right - 23, label + ': horizontal containment');
    assert.ok(r.composer.top >= r.root.top && r.composer.bottom <= r.root.bottom, label + ': settled vertical containment');
    if (await shell.getAttribute('data-phase') !== 'start') {
      assert.ok(Math.abs(r.composer.bottom - (r.root.bottom - 44)) < 1, label + ': intrinsic composer anchored 44px above bottom');
      assert.ok(r.history.bottom <= r.composer.top - 21, label + ': history yields height to composer');
    }
    assert.equal(r.mainScroll, 0, label + ': no programmatic hidden-container scroll');
    assert.equal(r.productScroll, 0, label + ': no programmatic product scroll');
    const input = await hit(slot.locator('.cv-composer-text'), label + ' input');
    assert.ok(input.width >= minInputWidth && input.height >= 24, label + ': usable input dimensions');
    for (const control of await slot.locator('.cv-composer-footer button:visible').all()) {
      const rect = await hit(control, label + ' footer control');
      assert.ok(rect.width >= 32 && rect.height >= 32, label + ': usable action target');
    }
    console.log(label + ': ' + JSON.stringify({ composer:r.composer, input, bottom:r.root.bottom }));
  };
  const mark = page => page.locator('.ui-shell [data-slot="composer"]').evaluate(element => { window.__shellV2Composer = element; });
  const toggle = page => page.locator('.ui-shell').getByRole('button', { name:/^(Collapse|Expand) sidebar$/ });
  const page = await open(1440, 1000);
  try {
    await mark(page);
    const atlas = page.locator('.ui-shell-agent-row').filter({ hasText:'Atlas' }).first();
    await hit(atlas, 'Atlas navigation'); await atlas.click();
    await page.waitForTimeout(850);
    await geometry(page, 'F3 plain 1440', 500);
    // Actual composed slots, not a stand-in: prefer the viewport axis until a
    // panel would collide. Check settled bounds/hits before controls are clicked.
    const shell = page.locator('.ui-shell');
    const keepDraft = 'Stationary column draft';
    const input = shell.locator('.cv-composer-text');
    await input.fill(keepDraft);
    const getWide = () => shell.evaluate(root => {
      const rect = selector => root.querySelector(selector).getBoundingClientRect().toJSON();
      const drawer = root.querySelector('.ui-shell-loadout');
      const style = getComputedStyle(drawer), divider = getComputedStyle(drawer.querySelector('.ui-shell-loadout-inner'));
      return { root:root.getBoundingClientRect().toJSON(), sidebar:rect('.ui-shell-sidebar'),
        composer:rect('[data-slot="composer"]'), history:rect('.cv-transcript-content'), header:rect('.ui-shell-header'),
        drawer:drawer.getBoundingClientRect().toJSON(), radius:style.borderRadius, shadow:style.boxShadow,
        borders:[divider.borderTopWidth, divider.borderRightWidth, divider.borderBottomWidth, divider.borderLeftWidth],
        same:root.querySelector('[data-slot="composer"]') === window.__shellV2Composer };
    });
    for (const width of [1600,1800,1440]) {
      await page.setViewportSize({ width, height:1000 });
      for (const collapsed of [false,true]) {
        const t = toggle(page);
        if ((await t.getAttribute('aria-expanded') === 'false') !== collapsed) await t.click();
        await page.waitForTimeout(380);
        const before = await getWide();
        const openLoadout = shell.locator('.ui-shell-header').getByRole('button', { name:'Open Loadout', exact:true });
        await hit(openLoadout, 'Open wide Loadout'); await openLoadout.click();
        await page.waitForTimeout(380);
        const after = await getWide();
        const panel = shell.locator('.ui-shell-loadout');
        assert.equal(await panel.getAttribute('role'), 'complementary');
        assert.equal(await panel.getAttribute('aria-modal'), null);
        assert.ok(Math.abs(after.drawer.width - 410) < 1, 'wide Loadout is 410px');
        assert.ok(Math.abs(after.drawer.right - after.root.right) < 1 && Math.abs(after.drawer.top - after.root.top) < 1 && Math.abs(after.drawer.bottom - after.root.bottom) < 1, 'wide Loadout is edge-flush/full height');
        assert.equal(after.radius, '0px'); assert.equal(after.shadow, 'none');
        assert.deepEqual(after.borders, ['0px','0px','0px','1px'], 'only left divider');
        const available = after.drawer.left - 24 - (after.sidebar.right + 24);
        const expectedWidth = Math.min(700, available);
        const centered = after.root.left + (after.root.width - expectedWidth)/2;
        const expectedLeft = Math.min(Math.max(centered,after.sidebar.right + 24),after.drawer.left - 24 - expectedWidth);
        assert.ok(Math.abs(after.composer.width - expectedWidth) < 1 && Math.abs(after.composer.left - expectedLeft) < 1, 'clamp only when the preferred viewport axis cannot fit');
        if (width >= 1600) {
          assert.ok(Math.abs(after.composer.left - before.composer.left) < 1 && Math.abs(after.composer.width - before.composer.width) < 1, 'fitting foreground stays stationary on wide Loadout opening');
          assert.equal(Math.round(after.composer.left - after.root.left), (width - 700)/2);
        }
        for (const column of [after.history]) {
          assert.ok(Math.abs(column.left - after.composer.left) < 1 && Math.abs(column.width - after.composer.width) < 1, 'history/composer share one column');
        }
        assert.ok(after.composer.left >= after.sidebar.right + 23 && after.composer.right <= after.drawer.left - 23, '24px gaps to sidebar/rail and wide drawer');
        assert.ok(after.same); assert.equal(await input.inputValue(), keepDraft);
        await hit(input, 'Wide composed input');
        await hit(panel.getByRole('button', { name:'Close Loadout', exact:true }), 'Close wide Loadout');
        await panel.getByRole('button', { name:'Close Loadout', exact:true }).click();
        await page.waitForTimeout(380);
        const restored = await getWide();
        assert.ok(Math.abs(restored.composer.left - before.composer.left) < 1 && Math.abs(restored.composer.width - before.composer.width) < 1, 'closing restores the same foreground bounds');
        console.log('v5 wide ' + width + ' rail=' + collapsed + ': ' + JSON.stringify({ before:before.composer, after:after.composer, panel:after.drawer }));
      }
    }
    await page.setViewportSize({ width:1440, height:1000 });
    if (await toggle(page).getAttribute('aria-expanded') === 'false') await toggle(page).click();
    await page.waitForTimeout(380);
    const slot = page.locator('.ui-shell [data-slot="composer"]');
    await slot.locator('.cv-composer-text').fill('A real composed draft\nwith multiple lines\nretained while resizing.');
    await hit(slot.locator('.cv-file-picker'), 'Attach file label');
    await slot.locator('input[type="file"]').setInputFiles({ name:'shell-height.txt', mimeType:'text/plain', buffer:Buffer.from('Local upload fixture') });
    await geometry(page, 'F3 attachment 1440', 500);
    await slot.locator('.cv-composer-text').evaluate(element => { element.style.height = '240px'; });
    await geometry(page, 'F3 multiline resize 1440', 500);
    const send = slot.getByRole('button', { name:'Send', exact:true });
    await hit(send, 'Send with attachment'); await send.click();
    await slot.getByText('Waiting for uploads', { exact:true }).waitFor();
    await slot.getByRole('button', { name:'Cancel', exact:true }).waitFor();
    await geometry(page, 'F3 upload wait 1440', 500);
    for (const width of [1167, 1024, 900]) {
      await page.setViewportSize({ width, height:750 }); await page.waitForTimeout(380);
      await geometry(page, 'F3 upload wait zoom-equivalent ' + width, 400);
    }
  } finally { await page.close(); }
  for (const width of [390, 320]) {
    const mobile = await open(width, 700);
    try {
      const t = toggle(mobile);
      await mark(mobile);
      assert.equal(await t.getAttribute('aria-expanded'), 'false', 'fresh compact frame is a rail');
      await geometry(mobile, 'F4 initial ' + width, 170);
      await hit(t, 'Expand compact navigation'); await t.click(); await mobile.waitForTimeout(380);
      const panel = await mobile.locator('.ui-shell-sidebar').boundingBox();
      assert.equal(panel.x, (await mobile.locator('.ui-shell').boundingBox()).x, 'compact overlay is flush with shell left');
      assert.ok(panel.x + panel.width <= width - 23, 'compact overlay remains viewport bounded');
      assert.equal(await mobile.locator('.ui-shell-main').evaluate(e => e.inert), true);
      await mobile.keyboard.press('Escape'); await mobile.waitForTimeout(380);
      assert.equal(await t.getAttribute('aria-expanded'), 'false', 'Escape closes local overlay');
      await t.click(); await mobile.waitForTimeout(380);
      const point = { x:width - 6, y:500 };
      assert.equal(await mobile.evaluate(p => document.elementFromPoint(p.x,p.y)?.classList.contains('ui-shell-nav-backdrop'), point), true);
      await mobile.mouse.click(point.x, point.y); await mobile.waitForTimeout(380);
      assert.equal(await t.getAttribute('aria-expanded'), 'false', 'backdrop closes local overlay');
      await t.click(); await mobile.waitForTimeout(380);
      const atlas = mobile.locator('.ui-shell-agent-row').filter({ hasText:'Atlas' }).first();
      await hit(atlas, 'Compact Atlas navigation'); await atlas.click(); await mobile.waitForTimeout(850);
      assert.equal(await t.getAttribute('aria-expanded'), 'false', 'navigation closes local overlay');
      await geometry(mobile, 'F4 navigated ' + width, 170);
      const input = mobile.locator('.cv-composer-text');
      await input.fill('Retain this compact draft');
      await mobile.setViewportSize({ width:1440, height:1000 }); await mobile.waitForTimeout(380);
      assert.equal(await t.getAttribute('aria-expanded'), 'true', 'viewport/navigation did not persist collapse to desktop model');
      assert.equal(await input.evaluate(e => e === document.activeElement), true, 'desktop reflow does not steal focus');
      assert.equal(await input.inputValue(), 'Retain this compact draft');
      await t.click(); await mobile.waitForTimeout(380);
      await mobile.setViewportSize({ width, height:700 }); await mobile.waitForTimeout(380);
      await t.click(); await mobile.waitForTimeout(380); // local expand, not a wide preference edit
      await t.click(); await mobile.waitForTimeout(380); // explicit local collapse
      await mobile.setViewportSize({ width:1440, height:1000 }); await mobile.waitForTimeout(380);
      assert.equal(await t.getAttribute('aria-expanded'), 'false', 'explicit desktop collapse survives compact overlay toggles');
      assert.equal(await input.inputValue(), 'Retain this compact draft');
    } finally { await mobile.close(); }
  }
}

// Release-compiled production App; controlled loopback transport, not runtime proof.
async function exerciseChatWidth(browser) {
 const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8140/');
 assert.ok(['127.0.0.1','localhost'].includes(base.hostname));
 for(const width of [2560,390]) {
  const context=await browser.newContext({viewport:{width,height:1000}});
  await context.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
  await context.request.post(new URL('/__test/control',base).href,{data:{reset:true}});
  const page=await context.newPage(),errors=[];page.on('pageerror',e=>errors.push(e.message));
  const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);
  const select=async()=>{await page.locator('[data-production-ui="opt-in"]').waitFor();await page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().waitFor({state:'attached'});await page.keyboard.press('Control+e');const input=page.getByRole('combobox',{name:'Find agent'});await input.fill('Atlas');await page.locator('[id$="-result-atlas"]').waitFor();await input.press('Enter');await page.locator('.cv-entry').first().waitFor();};
  await select();await page.locator('.cv-composer-text').fill('Retain width draft');
  const settings=page.getByRole('dialog',{name:'Settings',exact:true});
  const open=async()=>{await page.getByRole('button',{name:'Open Settings',exact:true}).click();await settings.waitFor();await settings.getByRole('button',{name:'General',exact:true}).click();await settings.getByRole('slider',{name:/Chat width/}).waitFor();};
  const close=async()=>{await settings.getByRole('button',{name:'Close Settings',exact:true}).click();await settings.waitFor({state:'hidden'});};
  const slider=settings.getByRole('slider',{name:/Chat width/});
  const measure=()=>page.evaluate(()=>{const rect=selector=>{const r=document.querySelector(selector).getBoundingClientRect();return {x:r.x,y:r.y,width:r.width,right:r.right}};return {transcript:rect('.cv-transcript-content'),entry:rect('.cv-entry'),composer:rect('.cv-composer'),host:rect('.ui-shell-composer'),overflow:document.documentElement.scrollWidth>innerWidth||document.body.scrollWidth>innerWidth};});
  const verify=async value=>{
   await page.waitForFunction(v=>getComputedStyle(document.querySelector('[data-production-ui]')).getPropertyValue('--ui-chat-width').trim()===v+'px',value);
   const m=await measure();const expected=Math.min(value,width===390?284:value);
   assert.ok(Math.abs(m.transcript.width-expected)<1,JSON.stringify(m));
   for(const r of[m.entry,m.composer,m.host]){assert.ok(Math.abs(r.width-m.transcript.width)<1,JSON.stringify(m));assert.ok(Math.abs(r.x-m.transcript.x)<1,JSON.stringify(m));assert.ok(r.x>=0&&r.right<=width+1);}
   assert.equal(m.overflow,false);return m;
  };
  await verify(700);await open();assert.equal(await slider.inputValue(),'700');
  await slider.focus();await slider.press('Home');assert.equal(await slider.inputValue(),'560');await verify(560);
  await slider.press('ArrowRight');assert.equal(await slider.inputValue(),'580');
  await slider.press('End');assert.equal(await slider.inputValue(),'1400');await verify(1400);
  // Native pointer interaction, not a scripted input event.
  const box=await slider.boundingBox();await page.mouse.click(box.x+box.width/2,box.y+box.height/2);
  const pointer=Number(await slider.inputValue());assert.ok(pointer>560&&pointer<1400);await verify(pointer);
  await slider.press('End');await close();const before=await verify(1400);
  assert.equal(await page.locator('.cv-composer-text').inputValue(),'Retain width draft');
  const frames=await page.evaluate(()=>new Promise(resolve=>{const values=[];const tick=()=>{const a=document.querySelector('.cv-entry').getBoundingClientRect(),b=document.querySelector('.cv-composer').getBoundingClientRect();values.push([a.x,a.width,b.x,b.width,b.y]);if(values.length===4)resolve(values);else requestAnimationFrame(tick)};requestAnimationFrame(tick)}));
  assert.ok(frames.every(f=>f.every((v,i)=>Math.abs(v-frames[0][i])<1)),'settled width must not jump across frames');
  await page.reload();await select();const restored=await verify(1400);assert.ok(Math.abs(before.composer.width-restored.composer.width)<1);
  await open();assert.equal(await slider.inputValue(),'1400');await slider.press('Home');await slider.press('ArrowRight');await slider.press('ArrowRight');await slider.press('ArrowRight');await slider.press('ArrowRight');await slider.press('ArrowRight');await slider.press('ArrowRight');await slider.press('ArrowRight');assert.equal(await slider.inputValue(),'700');await close();await verify(700);
  assert.deepEqual(errors,[]);await context.close();
 }
 console.log('Production Chat width widescreen+narrow PASS (controlled transport)');
}

// Compiled production UI with controlled loopback REST/SSE, not runtime proof.
async function exerciseLauncherCreate(browser) {
 const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
 assert.ok(['127.0.0.1','localhost'].includes(base.hostname));
 for (const width of [1440,390]) {
  const context=await browser.newContext({viewport:{width,height:900}});
  await context.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
  const control=async data=>assert.equal((await context.request.post(new URL('/__test/control',base).href,{data})).status(),200);
  await control({reset:true});
  const page=await context.newPage(), errors=[], mutations=[];
  page.on('pageerror',e=>errors.push(e.message));
  page.on('request',r=>{if(r.method()==='POST'&&new URL(r.url()).pathname.startsWith('/api/'))mutations.push({path:new URL(r.url()).pathname,body:r.postDataJSON()});});
  const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);
  await page.locator('[data-production-ui="opt-in"]').waitFor();
  await page.keyboard.press('Control+e');
  const input=page.getByRole('combobox',{name:'Find agent'}), row=page.locator('.ui-shell-launcher-result');
  await input.waitFor();await input.fill(' ');assert.equal(await row.filter({hasText:'Create “'}).count(),0);
  await input.fill('AtL');assert.equal(await row.filter({hasText:'Atlas'}).count(),1);
  await input.press('Enter');
  await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:'Atlas'}).waitFor();
  await page.locator('.cv-composer-text').fill('Keep Atlas draft');
  if(width===390)await page.getByRole('button',{name:'Expand sidebar',exact:true}).click();
  await page.keyboard.press('Control+e');await input.fill('Orchid '+width);
  assert.equal(await row.getAttribute('aria-selected'),'true');
  await input.evaluate(el=>el.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',bubbles:true,isComposing:true})));
  assert.equal(mutations.length,0,'IME cannot create');
  await control({delays:{'POST /agents':650},fail_next:[{request:'POST /agents',status:503,error:'Synthetic create failure'}]});
  const before=await page.locator('.ui-shell-launcher-dialog').boundingBox();
  await input.press('Enter');await input.press('Enter');
  await page.getByRole('option',{name:'Creating…'}).waitFor();
  assert.equal(mutations.filter(r=>r.path==='/api/v1/agents').length,1,'one pending POST');
  await page.getByRole('option',{name:/Retry creating/}).waitFor();
  assert.equal(await input.inputValue(),'Orchid '+width);
  const after=await page.locator('.ui-shell-launcher-dialog').boundingBox();assert.deepEqual(after,before,'stable failure geometry');
  const held = await holdRealResponse(page,'**/api/v1/agents',r=>r.method()==='POST');
  const until = async (read,label)=>{const end=Date.now()+10000;while(Date.now()<end){if(await read())return;await page.waitForTimeout(20);}throw new Error('Timed out: '+label);};
  try {
  await page.evaluate(()=>{window.__createFrames=[];window.__createSampling=true;const tick=()=>{if(!window.__createSampling)return;const shell=document.querySelector('.ui-shell');window.__createFrames.push({composers:document.querySelectorAll('.cv-composer-text').length,phase:shell?.dataset.phase,dialog:!!document.querySelector('.ui-shell-launcher-dialog'),glass:!!document.querySelector('.ui-switch-glass[data-active="true"]'),scenePresent:!!document.querySelector('.ui-shell-start-scene'),quotePresent:!!document.querySelector('.ui-shell-intro'),outgoing:[...document.querySelectorAll('.ui-shell-start-scene,.ui-shell-intro')].some(e=>e.getAnimations().some(a=>a.playState==='running')),scene:[...document.querySelectorAll('.ui-shell-start-scene')].some(e=>getComputedStyle(e).visibility!=='hidden'&&+getComputedStyle(e).opacity>0),quote:[...document.querySelectorAll('.ui-shell-intro')].some(e=>getComputedStyle(e).visibility!=='hidden'&&+getComputedStyle(e).opacity>0),active:document.querySelector('.ui-shell-agent-row[aria-current="page"]')?.textContent,draft:document.querySelector('.cv-composer-text')?.value});requestAnimationFrame(tick);};requestAnimationFrame(tick);});
  if(width===390)await row.click();else await input.press('Enter');
  await until(held.captured,'successful POST response captured');
  assert.equal(await page.locator('.cv-composer-text').inputValue(),'Keep Atlas draft','old draft survives pending create');
  assert.equal(await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:'Atlas'}).count(),1);
  } finally { await held.release(); }
  await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:'Orchid '+width}).waitFor();
  await page.waitForFunction(()=>{const e=document.querySelector('.cv-composer-text');return e&&document.activeElement===e;});
  await page.waitForFunction(()=>window.__createFrames.filter(f=>!f.dialog).length>=3);
  assert.equal(await page.locator('.ui-shell-launcher-dialog').count(),0);
  assert.equal(await page.locator('.cv-composer-text').inputValue(),'');
  const frames=await page.evaluate(()=>{window.__createSampling=false;return window.__createFrames;});
  assert.ok(frames.every(f=>f.composers===1),'one composer on every sampled frame');
  const closedFrames=frames.filter(f=>!f.dialog);assert.equal(closedFrames[0].scenePresent,false);assert.equal(closedFrames[0].quotePresent,false);
  for(const f of closedFrames) {assert.equal(f.outgoing,false);assert.equal(f.phase,'chat');assert.ok(f.active.includes('Orchid '+width));assert.equal(f.glass,false);assert.equal(f.scene,false);assert.equal(f.quote,false);assert.equal(f.draft,'');}

  assert.equal(mutations.length,2,'only failed + successful create: NO send/start');
  for(const r of mutations)assert.deepEqual(r.body,{title:'Orchid '+width});
  await page.screenshot({path:`/tmp/ctrl-e-created-${width}.png`});
  // A held create must not lock a reopened blank palette or steal a newer pick.
  await control({delays:{}});
  const late = await holdRealResponse(page,'**/api/v1/agents',r=>r.method()==='POST');
  try {
  await page.keyboard.press('Escape');await page.keyboard.press('Control+e');await input.fill('Delayed '+width);await input.press('Enter');
  await until(late.captured,'late POST response captured');
  await page.getByRole('option',{name:'Creating…'}).waitFor();
  await input.press('Escape');await page.keyboard.press('Control+e');await input.waitFor();
  assert.equal(await input.inputValue(),'');assert.equal(await input.isEditable(),true);
  await input.fill('Atlas');await input.press('Enter');
  await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:'Atlas'}).waitFor();
  } finally { await late.release(); }
  await page.keyboard.press('Control+e');await input.fill('Delayed '+width);
  await page.locator('.ui-shell-launcher-result[id*="-result-"]').filter({hasText:'Delayed '+width}).waitFor();
  await input.press('Escape');
  assert.equal(await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:'Atlas'}).count(),1,'late create cannot steal navigation');
  assert.equal(mutations.length,3,'one additional held create, still no send/start');
  assert.equal(await page.locator('.cv-composer-text').inputValue(),'Keep Atlas draft','previous draft retained on return');
  // Initial Start has a real scene/quote exit; direct creation must skip it.
  await control({reset:true});await page.evaluate(()=>localStorage.clear());await page.goto(url.href);
  await page.locator('.ui-shell[data-phase="start"]').waitFor();
  await page.keyboard.press('Control+e');await input.fill('From Start '+width);
  await page.evaluate(()=>{window.__startFrames=[];window.__startSampling=true;const tick=()=>{if(!window.__startSampling)return;const shell=document.querySelector('.ui-shell');window.__startFrames.push({dialog:!!document.querySelector('.ui-shell-launcher-dialog'),phase:shell?.dataset.phase,scenePresent:!!document.querySelector('.ui-shell-start-scene'),quotePresent:!!document.querySelector('.ui-shell-intro'),outgoing:[...document.querySelectorAll('.ui-shell-start-scene,.ui-shell-intro')].some(e=>e.getAnimations().some(a=>a.playState==='running')),scene:[...document.querySelectorAll('.ui-shell-start-scene')].some(e=>getComputedStyle(e).visibility!=='hidden'&&+getComputedStyle(e).opacity>0),quote:[...document.querySelectorAll('.ui-shell-intro')].some(e=>getComputedStyle(e).visibility!=='hidden'&&+getComputedStyle(e).opacity>0),glass:!!document.querySelector('.ui-switch-glass[data-active="true"]'),active:document.querySelector('.ui-shell-agent-row[aria-current="page"]')?.textContent,top:document.querySelector('.cv-composer-text')?.getBoundingClientRect().top});requestAnimationFrame(tick);};requestAnimationFrame(tick);});
  await input.press('Enter');
  await page.waitForFunction(()=>{const e=document.querySelector('.cv-composer-text');return e&&document.activeElement===e&&!document.querySelector('.ui-shell-launcher-dialog');});
  await page.waitForFunction(()=>window.__startFrames.filter(f=>!f.dialog).length>=4);
  const startFrames=await page.evaluate(()=>{window.__startSampling=false;return window.__startFrames.filter(f=>!f.dialog);});
  assert.equal(startFrames[0].scenePresent,false);assert.equal(startFrames[0].quotePresent,false);
  for(const f of startFrames){assert.equal(f.outgoing,false);assert.equal(f.phase,'chat');assert.ok(f.active.includes('From Start '+width));assert.equal(f.scene,false);assert.equal(f.quote,false);assert.equal(f.glass,false);assert.equal(f.top,startFrames[0].top,'composer position must not animate');}
  assert.equal(mutations.length,4,'initial Start create still no message/start');
  await page.waitForFunction(()=>!document.querySelector('.ui-shell-reduced'));
  assert.notEqual(await page.locator('.ui-shell-main').evaluate(e=>getComputedStyle(e).transitionDuration),'0s','normal motion returns after committed handoff');
  assert.deepEqual(errors,[]);await context.close();
 }
 console.log('Compiled production launcher create desktop+narrow PASS (controlled transport)');
}

(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  try {
    if (process.env.UI_CHAT_WIDTH === '1') { await exerciseChatWidth(browser); return; }
    if (process.env.UI_LAUNCHER_CREATE === '1') { await exerciseLauncherCreate(browser); return; }
    const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
    const traffic = [], errors = [];
    page.on('request', request => { if (/\/api\/|\/ws(?:\?|$)/.test(request.url())) traffic.push(request.url()); });
    page.on('websocket', socket => { if (new URL(socket.url()).pathname !== '/_dioxus') traffic.push(socket.url()); });
    page.on('pageerror', error => errors.push(String(error)));
    await page.goto(process.env.UI_SHELL_URL || 'http://127.0.0.1:8117/?ui-gallery=1&surface=shell');
    const shell = page.locator('.ui-shell');
    await shell.waitFor();
    const shot = async name => {
      if (!process.env.UI_SCREENSHOTS) return;
      fs.mkdirSync(process.env.UI_SCREENSHOTS, { recursive: true });
      await page.screenshot({ path: path.join(process.env.UI_SCREENSHOTS, name + '.png') });
    };
    await page.addStyleTag({ content: '.saturn-ui .ui-shell-slot-probe{background:rgb(21,42,63);color:rgb(90,80,70);border:3px solid rgb(111,99,88)}' });
    await shell.locator('[data-slot="composer"]').evaluate(slot => {
      const button = document.createElement('button');
      button.className = 'ui-shell-slot-probe'; button.textContent = 'Slot CSS probe'; slot.append(button);
    });
    const probe = shell.locator('.ui-shell-slot-probe');
    for (const hover of [false,true]) {
      if (hover) await probe.hover();
      const css = await probe.evaluate(e => { const s=getComputedStyle(e); return [s.backgroundColor,s.color,s.borderTopWidth]; });
      assert.deepEqual(css, ['rgb(21, 42, 63)','rgb(90, 80, 70)','3px'], 'shell does not restyle slotted controls');
    }
    await probe.evaluate(e => e.remove());
    const parity = await shell.evaluate(root => {
      const side = root.querySelector('.ui-shell-sidebar');
      const sideStyle = getComputedStyle(side);
      const identity = root.querySelector('.ui-shell-avatar');
      return { root:root.getBoundingClientRect().toJSON(), side:side.getBoundingClientRect().toJSON(),
        radius:sideStyle.borderRadius, shadow:sideStyle.boxShadow,
        avatarRadius:identity && getComputedStyle(identity).borderRadius,
        orbit:root.querySelectorAll('.ui-shell-exec-orbit').length };
    });
    assert.equal(parity.side.left, parity.root.left, 'canonical sidebar is flush left, not floating');
    assert.equal(parity.side.top, parity.root.top, 'canonical sidebar fills top edge');
    assert.equal(parity.side.bottom, parity.root.bottom, 'canonical sidebar fills bottom edge');
    assert.ok(Math.abs(parity.side.width - 280) < 1, 'fresh sidebar starts at 280px');
    assert.equal(parity.radius, '0px'); assert.equal(parity.shadow, 'none');
    const agentsHeading = shell.getByRole('button', { name:'Agents', exact:true });
    assert.equal(await agentsHeading.locator('.ui-shell-count').count(), 0, 'Agents heading has no total badge');
    const needsHeading = shell.locator('.ui-shell-needs > .ui-shell-section-toggle');
    assert.equal(await needsHeading.getAttribute('aria-expanded'), 'true');
    assert.equal(await needsHeading.locator('.ui-shell-count').count(), 0, 'expanded Needs you has no heading badge');
    assert.equal(await shell.locator('.ui-shell-request-row .ui-shell-count').count(), 2, 'individual request counts remain');
    await needsHeading.click();
    assert.equal(await needsHeading.getAttribute('aria-expanded'), 'false');
    assert.equal(await needsHeading.locator('.ui-shell-count').textContent(), '3', 'collapsed Needs you retains the correct total');
    assert.equal(await shell.locator('.ui-shell-needs-list').isVisible(), false);
    await needsHeading.click();
    assert.equal(await needsHeading.locator('.ui-shell-count').count(), 0, 'reopening removes only the heading badge');
    assert.equal(await shell.locator('.ui-shell-needs-list').isVisible(), true);
    assert.equal(parity.avatarRadius, '50%'); assert.ok(parity.orbit >= 2, 'working avatar uses front/back SVG rings');
    const favorites = shell.locator('.ui-shell-favorites');
    const favoriteRows = favorites.locator('.ui-shell-favorite-row');
    const favoriteCount = await favoriteRows.count();
    assert.ok(favoriteCount > 0);
    assert.equal(await favorites.locator('.ui-shell-favorites-count').textContent(), String(favoriteCount), 'Favorites keeps its own truthful plain count');
    const favoriteToggle = favorites.locator('.ui-shell-favorites-heading');
    const favoriteListId = await favoriteToggle.getAttribute('aria-controls');
    const favoriteList = favorites.locator('#' + favoriteListId);
    assert.ok(favoriteListId, 'Favorite disclosure names its stable list');
    assert.equal(await favoriteToggle.getAttribute('aria-expanded'), 'true', 'Favorites starts expanded');
    assert.equal(await favoriteList.isVisible(), true);
    await favoriteList.evaluate(e => { window.__shellFavoritesList = e; });
    await favoriteToggle.click();
    assert.equal(await favoriteToggle.getAttribute('aria-expanded'), 'false');
    assert.equal(await favoriteList.isVisible(), false);
    assert.equal(await favoriteRows.count(), favoriteCount, 'closed Favorite shortcuts stay mounted');
    assert.equal(await favoriteToggle.evaluate(e => e === document.activeElement), true, 'pointer collapse leaves focus on visible heading');
    await page.keyboard.press('Tab');
    assert.equal(await agentsHeading.evaluate(e => e === document.activeElement), true, 'Tab skips hidden Favorite shortcuts');
    await page.keyboard.press('Shift+Tab');
    assert.equal(await favoriteToggle.evaluate(e => e === document.activeElement), true);
    await page.keyboard.press('Enter');
    assert.equal(await favoriteToggle.getAttribute('aria-expanded'), 'true', 'Enter opens controlled Favorites');
    assert.equal(await favoriteList.isVisible(), true);
    await page.keyboard.press('Space');
    assert.equal(await favoriteToggle.getAttribute('aria-expanded'), 'false', 'Space closes controlled Favorites');
    assert.equal(await favoriteList.isVisible(), false);
    assert.equal(await favoriteToggle.evaluate(e => e === document.activeElement), true, 'keyboard collapse does not leave hidden focus');
    await favoriteToggle.click();
    assert.equal(await favoriteToggle.getAttribute('aria-expanded'), 'true', 'pointer reopens Favorites');
    assert.equal(await favoriteList.evaluate(e => e === window.__shellFavoritesList), true, 'one mounted Favorite list through toggles');
    assert.equal(await favorites.locator('.ui-shell-favorites-count').textContent(), String(favoriteCount), 'disclosure never changes membership/count');
    assert.equal(await favoriteToggle.locator('button').count(), 0, 'no nested heading controls');
    const favoriteParity = await shell.evaluate(root => {
      const rect = e => e.getBoundingClientRect().toJSON();
      const heading = root.querySelector('.ui-shell-favorites-heading');
      const hs = getComputedStyle(heading), count = getComputedStyle(root.querySelector('.ui-shell-favorites-count'));
      const sections = [...root.querySelector('.ui-shell-sidebar-scroll').children].map(e => e.className);
      const row = root.querySelector('.ui-shell-favorite-row');
      return { sections, heading:rect(heading), font:hs.fontSize, weight:hs.fontWeight, countBg:count.backgroundColor,
        row:rect(row), name:rect(row.querySelector('strong')), role:rect(row.querySelector('.ui-shell-favorite-role')), star:rect(row.querySelector('.ui-shell-favorite-star')),
        tree:[...root.querySelectorAll('.ui-shell-tree .ui-shell-agent-row')].slice(0,3).map(e => ({ rect:rect(e), text:rect(e.querySelector('strong')), avatar:rect(e.querySelector('.ui-shell-avatar')) })), root:rect(root) };
    });
    assert.ok(favoriteParity.sections.indexOf('ui-shell-needs') < favoriteParity.sections.indexOf('ui-shell-favorites') && favoriteParity.sections.indexOf('ui-shell-favorites') < favoriteParity.sections.indexOf('ui-shell-swarm'), 'Needs you → Favorites → Agents');
    assert.equal(favoriteParity.heading.height, 32); assert.equal(favoriteParity.font, '10px'); assert.equal(favoriteParity.weight, '700');
    assert.equal(favoriteParity.countBg, 'rgba(0, 0, 0, 0)', 'Favorite count is plain, not a badge');
    assert.equal(favoriteParity.row.height, 46);
    assert.ok(favoriteParity.role.top >= favoriteParity.name.bottom - 1 && favoriteParity.role.left === favoriteParity.name.left, 'Favorite role sits below the name, not in a pill');
    assert.ok(favoriteParity.star.left > favoriteParity.name.right && favoriteParity.star.right <= favoriteParity.row.right, 'trailing decorative star');
    assert.equal(await favorites.locator('button button').count(), 0, 'no nested Favorite action');
    for (const [index,expectedX] of [53,83,98].entries()) {
      const row = favoriteParity.tree[index];
      assert.equal(row.rect.height, 42); assert.ok(Math.abs(row.text.left - favoriteParity.root.left - expectedX) < 1, 'Favorite styling leaves hierarchy text anchors intact');
      assert.equal(row.avatar.width, [31,26,22][index]);
    }
    const singular = shell.getByRole('button', { name:'Sable descendants · 1 agent', exact:true });
    assert.ok((await singular.textContent()).includes('1 agent')); assert.ok(!(await singular.textContent()).includes('1 agents'));
    await page.waitForTimeout(4100);
    const quote = await shell.locator('.ui-shell-intro').evaluate(element => ({
      lines:[...element.querySelectorAll('.ui-shell-quote-line')].map(line => line.textContent),
      resolved:[...element.querySelectorAll('.ui-shell-quote-resolved')].every(glyph => getComputedStyle(glyph).opacity === '1'),
      font:getComputedStyle(element.querySelector('blockquote')).fontFamily,
      citeSpacing:getComputedStyle(element.querySelector('cite')).letterSpacing,
    }));
    assert.deepEqual(quote.lines, ['Living is worthwhile if one can', 'contribute in some small way to this', 'endless chain of progress.']);
    assert.ok(quote.resolved, 'ASCII resolve settles quote and author without replacing text');
    assert.ok(quote.font.includes('Times New Roman')); assert.equal(quote.citeSpacing, '1.43px');
    const branchToggle = shell.getByRole('button', { name:'Atlas descendants · 2 agents', exact:true });
    await branchToggle.click(); await page.waitForTimeout(310);
    assert.equal(await branchToggle.getAttribute('aria-expanded'), 'false');
    const branchBody = shell.locator('#' + await branchToggle.getAttribute('aria-controls'));
    assert.ok((await branchBody.boundingBox()).height < 1, 'collapsed branch releases descendant space');
    assert.equal(await branchBody.evaluate(node=>node.inert), true, 'collapsed descendants are inert');
    await branchToggle.click(); await page.waitForTimeout(310);
    assert.ok((await branchBody.boundingBox()).height >= 83, 'parent branch restores descendant slots');
    const favorite = favoriteRows.first();
    await favorite.focus(); await page.keyboard.press('Enter');
    assert.equal(await favorite.getAttribute('aria-current'), 'page', 'Favorite keyboard activation selects its existing agent');
    assert.equal(await favorites.locator('.ui-shell-favorites-count').textContent(), String(favoriteCount), 'selection does not mutate favorite membership');
    await page.waitForFunction(() => document.querySelector('.ui-shell').dataset.phase === 'chat');
    await shell.locator('.ui-shell-new').click();
    await page.waitForTimeout(850);
    const early = await shell.locator('.ui-shell-intro').evaluate(element => ({
      quote:[...element.querySelectorAll('blockquote .ui-shell-quote-resolved')].map(g => Number(getComputedStyle(g).opacity)),
      author:[...element.querySelectorAll('cite .ui-shell-quote-resolved')].map(g => Number(getComputedStyle(g).opacity)),
      noise:[...element.querySelectorAll('.ui-shell-quote-noise')].some(g => Number(getComputedStyle(g).opacity) > 0),
    }));
    assert.ok(early.quote.some(value => value > 0) && early.quote.some(value => value < 1), 'Start re-entry replays ASCII quote resolve');
    assert.ok(early.author.every(value => value === 0), 'author waits for entire quote plus 240ms');
    assert.ok(early.noise, 'ASCII noise is present during resolve');
    await page.waitForTimeout(3300);
    const toggle = () => shell.getByRole('button', { name: /^(Collapse|Expand) sidebar$/ });
    const bounds = async () => shell.evaluate(root => {
      const get = selector => { const r = root.querySelector(selector).getBoundingClientRect(); return { left:r.left, right:r.right, width:r.width, top:r.top }; };
      return { sidebar:get('.ui-shell-sidebar'), composer:get('.ui-shell-composer'), planet:get('.ui-shell-planet'), root:root.getBoundingClientRect().toJSON() };
    });
    for (const width of [1440, 1400, 1167, 1024, 900]) {
      await page.setViewportSize({ width, height: 1000 });
      for (const collapsed of [false, true]) {
        if ((await toggle().getAttribute('aria-expanded') === 'false') !== collapsed) await toggle().click();
        await page.waitForTimeout(380);
        const r = await bounds();
        assert.ok(r.composer.left >= r.sidebar.right + 23, 'composer clears sidebar');
        assert.ok(r.composer.right <= r.root.right - 23, 'composer clears right edge');
        assert.equal(r.planet.left, r.root.left, 'planet stays viewport anchored');
        assert.ok(Math.abs(r.sidebar.width - (collapsed ? 58 : 280)) < 1, 'rail endpoints');
        if (collapsed) {
          assert.equal(await favoriteToggle.getAttribute('tabindex'), '-1', 'hidden rail heading is not tabbable');
          assert.equal(await favoriteToggle.isVisible(), false, 'rail hides disclosure like other section headings');
          const favoriteCenter = await favoriteRows.first().locator('.ui-shell-avatar').evaluate(e => { const r=e.getBoundingClientRect(); return r.left + r.width/2 - e.closest('.ui-shell').getBoundingClientRect().left; });
          assert.ok(Math.abs(favoriteCenter - 29) < 1, 'Favorite identity shares the existing rail center');
        }
        const settings = shell.getByRole('button', { name:'Open Settings', exact:true });
        const gear = await settings.evaluate(element => { const r=element.getBoundingClientRect(); const h=document.elementFromPoint(r.left+r.width/2,r.top+r.height/2); return r.width >= 28 && r.height >= 28 && element.contains(h); });
        assert.ok(gear, 'explicit Settings gear remains visible and hit-testable expanded and in rail');
      }
    }
    await page.setViewportSize({ width:1440, height:1000 });
    await toggle().click(); await page.waitForTimeout(380);
    const resize = shell.getByRole('separator', { name:'Resize sidebar' });
    const r = await resize.boundingBox();
    await page.mouse.move(r.x + r.width/2, r.y + 100); await page.mouse.down();
    await page.mouse.move(207, r.y + 100); await page.waitForTimeout(380);
    assert.equal(await toggle().getAttribute('aria-expanded'), 'false');
    await page.mouse.move(208, r.y + 100); await page.waitForTimeout(380);
    assert.equal(await toggle().getAttribute('aria-expanded'), 'true', 'held gesture reopens at threshold');
    await page.mouse.up();
    await shot('ui-shell-held-reopen');
    await page.setViewportSize({ width:1100, height:1000 });
    const fixtureControls = page.locator('.ui-shell-preview-controls');
    const hold = page.getByLabel('Hold close intent (fixture)', { exact:true });
    const openDrawer = fixtureControls.getByRole('button', { name:'Loadout', exact:true });
    await hold.check(); await openDrawer.click();
    const drawer = shell.locator('.ui-shell-loadout');
    await page.waitForTimeout(50);
    assert.equal(await drawer.getAttribute('role'), 'dialog');
    assert.equal(await drawer.getAttribute('aria-modal'), 'true');
    assert.equal(await shell.locator('.ui-shell-product').evaluate(e => e.inert), true);
    await page.waitForFunction(()=>document.activeElement?.closest('.ui-shell-loadout') !== null);
    await drawer.evaluate(e => window.__shellLoadoutSlot = e.lastElementChild);
    for (let i=0;i<6;i++) {
      await page.keyboard.press(i%2 ? 'Shift+Tab' : 'Tab');
      assert.equal(await drawer.evaluate(e => e.contains(document.activeElement)), true);
    }
    await page.keyboard.press('Escape');
    assert.equal(await drawer.isVisible(), true, 'held close intent does not release controlled drawer');
    await drawer.getByRole('button', { name:'Close Loadout', exact:true }).click();
    assert.equal(await drawer.isVisible(), true);
    const beforeWide = await page.evaluate(() => document.activeElement.id || document.activeElement.getAttribute('aria-label'));
    await page.setViewportSize({ width:1440, height:1000 }); await page.waitForTimeout(50);
    assert.equal(await drawer.getAttribute('role'), 'complementary');
    assert.equal(await drawer.getAttribute('aria-modal'), null);
    assert.equal(await shell.locator('.ui-shell-product').evaluate(e => e.inert), false);
    assert.equal(await page.evaluate(() => document.activeElement.id || document.activeElement.getAttribute('aria-label')), beforeWide);
    await page.setViewportSize({ width:1100, height:1000 }); await page.waitForTimeout(50);
    assert.equal(await drawer.evaluate(e => e.contains(document.activeElement)), true);
    assert.equal(await drawer.evaluate(e => e.lastElementChild === window.__shellLoadoutSlot), true, 'one mounted Loadout slot across reflow');
    await hold.uncheck();
    await drawer.getByRole('button', { name:'Close Loadout', exact:true }).click(); await page.waitForTimeout(280);
    assert.equal(await drawer.isVisible(), false);
    assert.equal(await drawer.evaluate(e => e.inert && e.getAttribute('aria-hidden') === 'true'), true);
    assert.equal(await openDrawer.evaluate(e => e === document.activeElement), true, 'restore opener only after actual closure');
    await shot('ui-shell-drawer-closed');
    await page.getByLabel('Fixture submitted message', { exact:true }).fill('This is the actual submitted message.');
    await page.getByLabel('First send', { exact:true }).selectOption('create-fail');
    await page.getByRole('button', { name:'Submit fixture', exact:true }).click();
    assert.equal(await shell.getAttribute('data-phase'), 'start');
    assert.equal(await page.getByLabel('Fixture submitted message', { exact:true }).inputValue(), 'This is the actual submitted message.');
    await page.getByLabel('First send', { exact:true }).selectOption('send-fail');
    await page.getByRole('button', { name:'Submit fixture', exact:true }).click();
    await page.waitForTimeout(750);
    assert.equal(await shell.getAttribute('data-phase'), 'chat');
    assert.equal(await shell.locator('[data-slot="composer"]').count(), 1);
    await shell.getByText('This is the actual submitted message.', { exact:true }).waitFor();
    assert.equal(await page.getByLabel('Fixture submitted message', { exact:true }).inputValue(), '');
    assert.equal(await shell.getByRole('button', { name:'Retry', exact:true }).count(), 0);
    await shell.getByRole('button', { name:'Dismiss', exact:true }).click();
    assert.equal(await shell.getByText('This is the actual submitted message.', { exact:true }).count(), 0);
    await shot('ui-shell-send-failed-dismissed');
    await shell.getByRole('button', { name:'New chat', exact:true }).click();
    await page.getByLabel('Reduce motion', { exact:true }).check();
    assert.equal(await shell.evaluate(e => getComputedStyle(e).transitionDuration), '0s');
    await toggle().click();
    assert.equal(await shell.locator('.ui-shell-sidebar').evaluate(e => Math.round(e.getBoundingClientRect().width)), 58);
    await exerciseComposed(browser, process.env.UI_SHELL_URL || 'http://127.0.0.1:8117/?ui-gallery=1&surface=shell', traffic, errors);
    assert.deepEqual(traffic, []); assert.deepEqual(errors, []);
    console.log('Shell geometry, held drag, first-send failures, single slot, intrinsic composed height, compact rail/overlay, reduced motion, isolation: PASS');
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
