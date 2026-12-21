const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const {holdRealResponse} = require('./ui-held-response.cjs');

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
    if (process.env.UI_CHAT_WIDTH === '1') await exerciseChatWidth(browser);
    else await exerciseLauncherCreate(browser);
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
