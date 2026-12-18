// Adversarial real-App requests against the loopback deterministic transport.
const assert=require('node:assert/strict');const{chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8141/');assert.ok(['127.0.0.1','localhost'].includes(base.hostname));
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function until(read,predicate,label){const end=Date.now()+12000;do{const v=await read();if(predicate(v))return v;await sleep(30);}while(Date.now()<end);throw Error('Timed out: '+label);}
(async()=>{const browser=await chromium.launch({headless:true,...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
async function scenario(name,run){const context=await browser.newContext({viewport:{width:1440,height:900},timezoneId:'UTC'});
 await context.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
 const control=async data=>{assert.equal((await context.request.post(new URL('/__test/control',base).href,{data})).status(),200);};
 const state=async()=>(await context.request.get(new URL('/__test/state',base).href)).json();
 await control({reset:true});const page=await context.newPage(),errors=[];page.on('pageerror',e=>errors.push(e.message));
 const select=async title=>{await page.locator('.ui-shell-agent-row').filter({hasText:title}).first().click();await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:title}).first().waitFor();};
 const open=async()=>{const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);await page.locator('[data-production-ui="opt-in"]').waitFor();await select('Atlas');await page.getByRole('button',{name:'Open Loadout',exact:true}).click();};
 try{await run({page,control,state,select,open});assert.deepEqual(errors,[]);assert.deepEqual((await state()).unexpected,[]);console.log('PASS '+name);}finally{await context.close();}
}
try{
 await scenario('stale agent hydration cannot replace current selection',async({page,control,state,select,open})=>{
  await control({delays:{'GET /agents/atlas':500}});await open();
  await until(state,s=>s.requests.some(r=>r.path==='/agents/atlas'),'A hydration admitted');
  await select('Juniper');const input=page.locator('.ui-shell-loadout').getByLabel('Name',{exact:true});
  await until(()=>input.inputValue(),v=>v==='Juniper','B hydrated');await sleep(650);
  assert.equal(await input.inputValue(),'Juniper');assert.match(await page.locator('.ui-shell-agent-row[aria-current="page"]').first().innerText(),/Juniper/);
 });
 await scenario('unmount during preflight prevents PUT',async({page,control,state,open})=>{
  await open();const panel=page.locator('.ui-shell-loadout'),name=panel.getByLabel('Name',{exact:true});await until(()=>name.isEnabled(),v=>v,'hydrated');await name.fill('Never dispatched');
  await control({delays:{'GET /agents/atlas':700}});
  const count=(await state()).requests.filter(r=>r.method==='GET'&&r.path==='/agents/atlas').length;
  await panel.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(state,s=>s.requests.filter(r=>r.method==='GET'&&r.path==='/agents/atlas').length>count,'preflight in flight');
  await page.goto(new URL('/',base).href);await sleep(850);
  assert.equal((await state()).requests.filter(r=>r.method==='PUT'&&r.path==='/agents/atlas').length,0);
 });
 await scenario('capability revocation during preflight prevents PUT',async({page,control,state,open})=>{
  await open();const panel=page.locator('.ui-shell-loadout'),name=panel.getByLabel('Name',{exact:true});await until(()=>name.isEnabled(),v=>v,'hydrated');await name.fill('Revoked draft');
  await control({delays:{'GET /agents/atlas':700}});const count=(await state()).requests.filter(r=>r.method==='GET'&&r.path==='/agents/atlas').length;
  await panel.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(state,s=>s.requests.filter(r=>r.method==='GET'&&r.path==='/agents/atlas').length>count,'preflight in flight');
  await control({events:[{name:'agent.terminated',data:{type:'agent_terminated',id:'atlas',reason:'Test revocation'}}]});await sleep(850);
  assert.equal((await state()).requests.filter(r=>r.method==='PUT'&&r.path==='/agents/atlas').length,0);
 });
 await scenario('failed canonical refetch is not Saved and retry is sparse',async({page,control,state,open})=>{
  await open();const panel=page.locator('.ui-shell-loadout'),name=panel.getByLabel('Name',{exact:true});await until(()=>name.isEnabled(),v=>v,'hydrated');await name.fill('Canonical retry');
  await control({delays:{'PUT /agents/atlas':400}});
  await panel.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(state,s=>s.requests.some(r=>r.method==='PUT'&&r.path==='/agents/atlas'),'PUT admitted');
  await control({fail_next:[{request:'GET /agents/atlas'}]});
  await panel.getByText(/Save or canonical refresh failed/).waitFor();assert.equal(await name.inputValue(),'Canonical retry');
  assert.equal(await panel.getByText('Saved',{exact:true}).count(),0);
  assert.equal((await state()).agents.atlas.title,'Canonical retry','server write succeeded; refetch failed');
  await control({delays:{}});await panel.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(()=>panel.getByText('Saved',{exact:true}).count(),n=>n>0,'canonical retry saved');
  const writes=(await state()).requests.filter(r=>r.method==='PUT'&&r.path==='/agents/atlas');
  assert.deepEqual(writes.map(r=>r.body),[{title:'Canonical retry'},{title:'Canonical retry'}]);
 });
 await scenario('canonical xhigh/max efforts remain visible and sparse across saves/reload',async({page,control,state,open})=>{
  const agents=(await state()).agents;agents.atlas.reasoning_effort='xhigh';agents.atlas.skill_scout_reasoning_effort='max';
  agents.atlas.model='test-model';agents.atlas.skill_scout_model='test-model';await control({agents});await open();
  const panel=page.locator('.ui-shell-loadout'),name=panel.locator('#production-loadout-atlas-name');
  await until(()=>name.isEnabled(),v=>v,'canonical hydration');await panel.locator('[data-section="advanced"] .loadout-disclosure-toggle').click();
  const effort=panel.locator('#production-loadout-atlas-model-effort'),scout=panel.locator('#production-loadout-atlas-skill-scout-effort');
  assert.equal(await effort.inputValue(),'xhigh');assert.equal(await scout.inputValue(),'max');
  await panel.locator('[data-section="agent"] .loadout-disclosure-toggle').click();
  await name.fill('Sparse effort rename');await panel.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(state,s=>s.agents.atlas.title==='Sparse effort rename','rename write observed');
  await panel.locator('.loadout-panel > .ui-feedback',{hasText:'Saved'}).waitFor();
  assert.deepEqual((await state()).requests.filter(r=>r.method==='PUT'&&r.path==='/agents/atlas').at(-1).body,{title:'Sparse effort rename'});
  await effort.selectOption('max');await scout.selectOption('xhigh');
  await panel.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(state,s=>s.agents.atlas.reasoning_effort==='max'&&s.agents.atlas.skill_scout_reasoning_effort==='xhigh','effort write');
  assert.deepEqual((await state()).requests.filter(r=>r.method==='PUT'&&r.path==='/agents/atlas').at(-1).body,{reasoning_effort:'max',skill_scout_reasoning_effort:'xhigh'});
  await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
  await page.locator('.ui-shell-agent-row').filter({hasText:'Sparse effort rename'}).first().click();await page.getByRole('button',{name:'Open Loadout',exact:true}).click();
  await until(()=>name.isEnabled(),v=>v,'reloaded hydration');await panel.locator('[data-section="advanced"] .loadout-disclosure-toggle').click();
  assert.equal(await effort.inputValue(),'max');assert.equal(await scout.inputValue(),'xhigh');
 });
 await scenario('manual revert consumes stale guard without close; unrelated pending target still blocks discard',async({page,control,state})=>{
  const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);await page.locator('[data-production-ui="opt-in"]').waitFor();
  await page.getByRole('button',{name:'Open Settings',exact:true}).click();
  const settings=page.getByRole('dialog',{name:'Settings',exact:true}),canvas=settings.getByLabel('Canvas addendum',{exact:true});
  await canvas.fill('Pending global guidance');await control({delays:{'PUT /settings/system-prompt':5000}});
  await settings.getByRole('button',{name:'Apply',exact:true}).click();await until(state,s=>s.requests.some(r=>r.method==='PUT'&&r.path==='/settings/system-prompt'),'global write admitted');
  await settings.getByRole('button',{name:'Skills',exact:true}).click();await settings.getByRole('option',{name:/review-brief/}).click();await settings.getByRole('button',{name:'Open shared skill editor',exact:true}).click();
  const editor=page.getByRole('dialog',{name:'Edit review-brief',exact:true}),body=editor.getByLabel('Main instructions',{exact:true});
  await until(()=>body.inputValue(),v=>v==='Keep claims supported.','body hydrated');await body.fill('Temporary draft');
  await editor.getByRole('button',{name:'Cancel',exact:true}).click();
  const guard=page.getByRole('dialog',{name:'Unapplied changes',exact:true});await guard.waitFor();
  assert.equal(await guard.getByRole('button',{name:'Discard and continue',exact:true}).isEnabled(),false);
  // Deliver a late native input event to the real bound handler, as if it
  // had queued before the guard became modal. No controller/product patch.
  await body.evaluate(node=>{node.value='Keep claims supported.';node.dispatchEvent(new InputEvent('input',{bubbles:true,inputType:'insertText',data:null}));});
  assert.equal(await guard.isVisible(),true,'clean guarded target still waits for unrelated global write');
  assert.equal(await guard.getByRole('button',{name:'Discard and continue',exact:true}).isEnabled(),false);
  await guard.waitFor({state:'hidden'});assert.equal(await editor.isVisible(),true,'reverted guard consumes close intent, never auto-closes editor');
  assert.equal(await body.inputValue(),'Keep claims supported.');
  await editor.getByRole('button',{name:'Cancel',exact:true}).click();await editor.waitFor({state:'hidden'});
 });
}finally{await browser.close();}})().catch(e=>{console.error(e);process.exit(1);});
