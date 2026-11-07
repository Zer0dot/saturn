// #463 Models & providers + Model tiers ladder on the REAL opt-in App against
// the deterministic loopback test server. Usage: UI_PRODUCTION_URL=… [SHOTS=dir] node …
const assert=require('node:assert/strict');
const{chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8141/');
assert.ok(['127.0.0.1','localhost'].includes(base.hostname),'loopback transport only');
const shots=process.env.SHOTS;
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function until(read,predicate,label){const end=Date.now()+12000;let v;do{v=await read();if(predicate(v))return v;await sleep(40);}while(Date.now()<end);throw Error('Timed out: '+label+' last='+JSON.stringify(v));}
const FULL=['off','low','medium','high','max'];
(async()=>{
 const browser=await chromium.launch({headless:true,...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
 for(const [width,height,tag] of [[1400,900,'desktop'],[420,860,'narrow']]){
  const context=await browser.newContext({viewport:{width,height},timezoneId:'UTC'});
  await context.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
  const api=p=>new URL(p,base).href;
  const control=async data=>assert.equal((await context.request.post(api('/__test/control'),{data})).status(),200);
  const state=async()=>(await context.request.get(api('/__test/state'))).json();
  const posts=async()=>(await state()).requests.filter(r=>r.method==='POST'&&r.path==='/settings/tier-models');
  const page=await context.newPage(),errors=[];page.on('pageerror',e=>errors.push(e.message));
  const shot=async name=>{if(shots)await page.screenshot({path:`${shots}/463-ladder-${tag}-${name}.png`});};
  const ladder=page.locator('[data-testid="tier-ladder"]');
  const row=t=>ladder.locator(`.ladder-row[data-tier="${t}"]`);
  const levels=t=>row(t).locator('.ladder-seg input').evaluateAll(e=>e.map(i=>i.value));
  const effort=t=>row(t).locator('.ladder-seg input:checked').evaluateAll(e=>e.map(i=>i.value)[0]??null);
  const model=t=>page.locator('#ladder-model-'+t).getAttribute('aria-label');
  const effortWidth=t=>row(t).locator('.ladder-effort').evaluate(e=>Math.round(e.getBoundingClientRect().width*10)/10);
  const slot=()=>ladder.locator('.ladder-slot').evaluate(e=>({h:e.getBoundingClientRect().height,active:e.dataset.active,text:e.innerText.trim()}));
  const active=()=>page.evaluate(()=>[document.activeElement?.id||'',document.activeElement?.dataset?.model||'']);
  const pick=async(t,id)=>{await page.locator('#ladder-model-'+t).click();await page.locator(`#ladder-pop-${t} [data-model="${id}"]`).click();await until(()=>model(t),v=>v.includes(id==='mini-a'?'Mini A':id==='opus-x'?'Opus X':id==='haiku-flash'?'Haiku Flash':'Test model'),t+' -> '+id);};
  const overflow=()=>page.evaluate(()=>{const d=document.documentElement,g=document.querySelector('#settings-lane-dialog');return {doc:d.scrollWidth-d.clientWidth,dialog:g?g.scrollWidth-g.clientWidth:0};});
  const log=(...a)=>console.log(tag,...a);
  try{
   await control({reset:true});const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);
   await page.locator('[data-production-ui="opt-in"]').waitFor();
   await page.getByRole('button',{name:'Open Settings',exact:true}).click();
   const settings=page.locator('#settings-lane-dialog');await settings.waitFor();
   await settings.locator('.ui-nav-button',{hasText:'Models & providers'}).click();
   await ladder.waitFor();
   // Provider list + inspector.
   const split=page.locator('#providers-split');await split.waitFor();
   const providerRows=await split.locator('[role="option"],.settings-split-row').count();
   log('provider rows',providerRows);assert.ok(providerRows>=2,'provider list rows');
   // Stored model/effort/default.
   await until(()=>model('normal'),v=>v?.includes('Test model'),'stored normal model');
   assert.match(await model('cheap'),/Haiku Flash/);assert.match(await model('powerful'),/Opus X/);
   assert.equal(await row('cheap').locator('.ladder-noeffort').innerText(),'Not adjustable');
   assert.deepEqual(await levels('normal'),FULL);assert.equal(await effort('normal'),'high');
   assert.deepEqual(await levels('powerful'),['low','medium','high','xhigh']);assert.equal(await effort('powerful'),'xhigh');
   assert.equal(await row('normal').locator('input[name="ladder-default"]').isChecked(),true,'stored default');
   const slot0=await slot();assert.equal(slot0.active,'false');log('slot idle',slot0);
   const width0=await effortWidth('normal'),widthP=await effortWidth('powerful');log('effort width normal/powerful',width0,widthP);
   await shot('stored');
   // Popover keyboard: open focuses selected, ArrowDown moves, Escape closes + restores focus.
   await page.locator('#ladder-model-normal').click();await page.locator('#ladder-pop-normal').waitFor();
   await until(active,v=>v[1]==='test-model','open focuses selected option');
   await page.keyboard.press('ArrowDown');await until(active,v=>v[1]==='mini-a','ArrowDown');
   await shot('popover');
   await page.keyboard.press('Escape');await until(()=>page.locator('#ladder-pop-normal').count(),c=>c===0,'Escape closes');
   await until(active,v=>v[0]==='ladder-model-normal','Escape restores focus');
   assert.match(await model('normal'),/Test model/,'Escape does not change model');
   // Enter selects; identical level set keeps level.
   await page.keyboard.press('Enter');await page.locator('#ladder-pop-normal').waitFor();
   await until(active,v=>v[1]==='test-model','reopen focus');
   await page.keyboard.press('ArrowDown');await page.keyboard.press('Enter');
   await until(()=>model('normal'),v=>v.includes('Mini A'),'Enter selects Mini A');
   assert.equal(await effort('normal'),'high','identical set keeps level');
   const s1=await slot();log('after identical switch',s1);assert.equal(s1.active,'true');assert.match(s1.text,/1 unsaved change/);
   // Different set → medium; width constant.
   await pick('normal','opus-x');assert.deepEqual(await levels('normal'),['low','medium','high','xhigh']);
   assert.equal(await effort('normal'),'medium','different set resets to medium');
   const width1=await effortWidth('normal');log('effort width after switch',width1);assert.equal(width1,width0,'effort control width constant');
   // Non-adjustable model.
   await pick('powerful','haiku-flash');assert.equal(await row('powerful').locator('.ladder-noeffort').innerText(),'Not adjustable');
   await row('cheap').locator('input[name="ladder-default"]').check();
   const s2=await slot();log('after 3 edits',s2);assert.equal(s2.h,slot0.h,'slot height constant');
   await shot('dirty');
   // Discard reverts.
   await ladder.getByRole('button',{name:'Discard',exact:true}).click();
   await until(()=>model('normal'),v=>v.includes('Test model'),'discard model');
   assert.equal(await effort('normal'),'high');assert.match(await model('powerful'),/Opus X/);assert.equal(await effort('powerful'),'xhigh');
   assert.equal(await row('normal').locator('input[name="ladder-default"]').isChecked(),true);
   assert.equal((await slot()).active,'false');assert.equal((await posts()).length,0,'discard sends nothing');
   // Apply sends exactly one POST.
   await pick('normal','mini-a');await row('powerful').locator('.ladder-seg',{hasText:'High'}).first().click();
   await row('powerful').locator('input[name="ladder-default"]').check();
   log('before apply',await slot());
   await ladder.getByRole('button',{name:'Apply',exact:true}).click();
   await until(slot,v=>v.active==='false','apply settles');
   const sent=await posts();log('POST bodies',JSON.stringify(sent.map(r=>r.body)));assert.equal(sent.length,1,'one POST');
   const tiers=(await state()).settings['/settings/tier-models'];log('server tiers',JSON.stringify(tiers));
   assert.equal(tiers.normal,'mini-a');assert.equal(tiers.efforts.powerful,'high');assert.equal(tiers.default_tier,'powerful');
   assert.match(await model('normal'),/Mini A/);assert.equal(await effort('normal'),'high');assert.equal(await effort('powerful'),'high');
   assert.equal(await row('powerful').locator('input[name="ladder-default"]').isChecked(),true);
   await shot('applied');
   // Server rejects effort outside the model's levels.
   const bad=await context.request.post(api('/api/v1/settings/tier-models'),{data:{efforts:{normal:'xhigh'}}});
   assert.equal(bad.status(),400);assert.equal((await bad.json()).code,'unsupported_effort');
   const o=await overflow();log('overflow',o);assert.equal(o.doc,0);assert.equal(o.dialog,0);
   await split.scrollIntoViewIfNeeded();await shot('providers');
   assert.deepEqual(errors,[],'page errors');log('OK');
  }catch(e){await shot('failure').catch(()=>{});console.error(tag,'FAIL',e.message,'errors',errors);process.exitCode=1;}
  await context.close();
 }
 await browser.close();
})();
