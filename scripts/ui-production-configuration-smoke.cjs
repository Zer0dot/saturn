// Real opt-in App/controllers; isolated deterministic REST/SSE, never live data.
const assert=require('node:assert/strict');
const{chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8141/');
assert.ok(['127.0.0.1','localhost'].includes(base.hostname),'loopback transport only');
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function until(read,predicate,label){const end=Date.now()+12000;do{const v=await read();if(predicate(v))return v;await sleep(40);}while(Date.now()<end);throw Error('Timed out: '+label);}
(async()=>{
 const browser=await chromium.launch({headless:true,...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
 const context=await browser.newContext({viewport:{width:1440,height:900},timezoneId:'UTC'});
 await context.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
 const control=async data=>{const r=await context.request.post(new URL('/__test/control',base).href,{data});assert.equal(r.status(),200);};
 const state=async()=>(await context.request.get(new URL('/__test/state',base).href)).json();
 const mutations=async(path)=>(await state()).requests.filter(r=>r.method==='PUT'&&r.path===path);
 const page=await context.newPage(),errors=[];page.on('pageerror',e=>errors.push(e.message));
 const select=async(name)=>{await page.locator('.ui-shell-agent-row').filter({hasText:name}).first().click();await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:name}).first().waitFor();};
 const loadout=page.locator('.ui-shell-loadout');
 // Loadout sections start collapsed and their bodies are inert; a user opens them before editing.
 // Open state is shared for the page session, so expanding once keeps them open for every agent.
 // An agent switch keeps an open Loadout drawer open, and its Open button is hidden while it is.
 const openLoadout=async()=>{if(await page.locator('.ui-shell-loadout[data-open="true"]').count()===0)await page.getByRole('button',{name:'Open Loadout',exact:true}).click();await page.locator('.ui-shell-loadout[data-open="true"]').waitFor();};
 const expand=async(...sections)=>{for(const id of sections){const toggle=loadout.locator(`.loadout-disclosure[data-section="${id}"] .loadout-disclosure-toggle`);if(await toggle.getAttribute('aria-expanded')==='false')await toggle.click();await loadout.locator(`.loadout-disclosure[data-section="${id}"] .loadout-disclosure-toggle[aria-expanded="true"]`).waitFor();}};
 try{
  await control({reset:true});const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);
  await page.locator('[data-production-ui="opt-in"]').waitFor();await select('Atlas');
  await openLoadout();await expand('agent','instructions');
  const name=loadout.getByLabel('Name',{exact:true}),guidance=loadout.getByLabel('Agent instructions',{exact:true});
  await until(()=>name.inputValue(),v=>v==='Atlas','agent hydration');
  await name.fill('Atlas renamed');await guidance.fill('Only agent instructions');
  await control({fail_next:[{request:'PUT /agents/atlas'}]});
  await loadout.getByRole('button',{name:'Apply',exact:true}).click();
  await loadout.getByText(/Save or canonical refresh failed/).waitFor();
  assert.equal(await name.inputValue(),'Atlas renamed');assert.equal(await guidance.inputValue(),'Only agent instructions');
  await loadout.getByRole('button',{name:'Apply',exact:true}).click();
  await until(state,s=>s.agents.atlas.system_prompt==='Only agent instructions','instruction retry canonical');
  await until(()=>loadout.getByRole('button',{name:'Apply',exact:true}).isEnabled(),v=>!v,'instruction saved/refetched');
  assert.equal(await name.inputValue(),'Atlas renamed','instruction save preserves separate staged name');
  assert.deepEqual((await mutations('/agents/atlas')).map(r=>r.body),[{system_prompt:'Only agent instructions'},{system_prompt:'Only agent instructions'}]);
  await loadout.getByRole('button',{name:'Apply name, model and effort',exact:true}).click();
  await until(state,s=>s.agents.atlas.title==='Atlas renamed','rename canonical');
  await until(()=>loadout.getByRole('button',{name:'Apply name, model and effort',exact:true}).isEnabled(),v=>!v,'rename refetched');
  // Apply is also disabled while the save is still in flight; an agent switch then is held behind the
  // pending-save guard and dropped when the save lands. Switch only once nothing is unapplied or saving.
  await loadout.locator('.loadout-apply-footer[data-open="false"]').waitFor({state:'attached'});
  assert.deepEqual((await mutations('/agents/atlas')).at(-1).body,{title:'Atlas renamed'},'rename never clears untouched override fields');
  await select('Juniper');await openLoadout();
  await until(()=>name.isEditable(),Boolean,'B canonical control admitted');await until(()=>name.inputValue(),v=>v==='Juniper','B hydrated');
  await name.fill('Juniper draft');await until(()=>loadout.getByRole('button',{name:'Apply name, model and effort',exact:true}).isEnabled(),Boolean,'B draft admitted to controller');
  await page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().click();
  const selectionGuard=page.getByRole('dialog',{name:'Unapplied changes',exact:true});await selectionGuard.waitFor();
  assert.equal(await page.locator('.cv-transcript').getAttribute('id'),'production-history-juniper','guard precedes selection');
  await selectionGuard.getByRole('button',{name:'Keep editing',exact:true}).click();
  assert.equal(await name.inputValue(),'Juniper draft','Keep preserves the admitted per-agent draft');
  assert.equal(await page.locator('.cv-transcript').getAttribute('id'),'production-history-juniper');
  await loadout.getByRole('button',{name:'Reset agent configuration',exact:true}).click();
  await until(()=>name.inputValue(),value=>value==='Juniper','explicit reset returns B to canonical');
  await select('Atlas');await openLoadout();
  await until(()=>name.inputValue(),v=>v==='Atlas renamed','A canonical cache');
  await select('Juniper');await openLoadout();
  await until(()=>name.inputValue(),v=>v==='Juniper','B canonical after explicit reset');
  await select('Atlas');

  await page.getByRole('button',{name:'Open Settings',exact:true}).click();
  const settings=page.getByRole('dialog',{name:'Settings',exact:true});await settings.waitFor();
  await until(()=>settings.evaluate(node=>getComputedStyle(node).backgroundColor),v=>v==='rgb(17, 18, 19)','Settings foundation styles');
  const box=await settings.boundingBox(),{width}=page.viewportSize();
  assert.ok(box && box.y>0 && box.width>900 && box.width<=width-48 && Math.abs(box.x-(width-box.width)/2)<1,
    'desktop Settings is wide, centered and keeps viewport gutters');
  assert.equal(await settings.getByRole('button',{name:'Account',exact:true}).count(),1);
  assert.equal(await settings.getByRole('button',{name:'Models & providers',exact:true}).count(),1);
  await settings.getByRole('button',{name:'Instructions',exact:true}).click();
  const canvas=settings.getByLabel('Canvas addendum',{exact:true});await canvas.fill('Global synthetic guidance');
  await control({fail_next:[{request:'PUT /settings/system-prompt'}]});
  await settings.getByRole('button',{name:'Apply',exact:true}).click();
  await settings.getByText(/Save or canonical refresh failed/).waitFor();assert.equal(await canvas.inputValue(),'Global synthetic guidance');
  await control({delays:{'PUT /settings/system-prompt':500}});
  await settings.getByRole('button',{name:'Apply',exact:true}).click();
  await settings.getByRole('button',{name:'Close Settings',exact:true}).click();
  const guard=page.getByRole('dialog',{name:'Unapplied changes',exact:true});await guard.waitFor();
  assert.equal(await guard.getByRole('button',{name:'Discard and continue',exact:true}).isEnabled(),false,'pending save blocks discard');
  await until(state,s=>s.settings['/settings/system-prompt'].value==='Global synthetic guidance','global canonical');
  await guard.waitFor({state:'hidden'});
  assert.equal(await settings.isVisible(),true,'successful save consumes stale close intent without auto-closing Settings');
  assert.equal(await canvas.inputValue(),'Global synthetic guidance');await control({delays:{}});

  await settings.getByRole('button',{name:'Skills',exact:true}).click();
  assert.match(await settings.getByRole('option',{name:/review-brief/}).innerText(),/Unattached/,'canonical empty associations are rendered as unattached');
  await settings.getByRole('option',{name:/review-brief/}).click();
  await settings.getByRole('button',{name:'Open shared skill editor',exact:true}).click();
  const editor=page.getByRole('dialog',{name:'Edit review-brief',exact:true});await editor.waitFor();
  const body=editor.getByLabel('Main instructions',{exact:true});await until(()=>body.inputValue(),v=>v==='Keep claims supported.','shared body hydration');
  assert.equal(await editor.getByRole('button',{name:'Add supporting file',exact:true}).count(),0);
  assert.equal(await editor.getByLabel('Apply changes to',{exact:true}).count(),0);
  await body.fill('Updated shared synthetic guidance');await control({fail_next:[{request:'PUT /skills/review-brief'}]});
  await editor.getByRole('button',{name:'Apply',exact:true}).click();await editor.getByText(/Save or canonical refresh failed/).waitFor();
  assert.equal(await body.inputValue(),'Updated shared synthetic guidance');
  await editor.getByRole('button',{name:'Apply',exact:true}).click();
  await until(state,s=>s.skills['review-brief'].body==='Updated shared synthetic guidance','shared body canonical');
  await until(()=>editor.getByRole('button',{name:'Apply',exact:true}).isEnabled(),v=>!v,'skill canonical refetch');
  assert.deepEqual((await mutations('/skills/review-brief')).at(-1).body,{body:'Updated shared synthetic guidance'});
  assert.deepEqual((await state()).skills['review-brief'].files,[{path:'reference.md',size_bytes:14}]);
  await editor.getByRole('button',{name:'Cancel',exact:true}).click();await editor.waitFor({state:'hidden'});
  await settings.getByRole('button',{name:'Close Settings',exact:true}).click();await settings.waitFor({state:'hidden'});
  await openLoadout();await expand('skills');
  await loadout.getByRole('button',{name:'Add skills',exact:true}).click();
  const picker=page.getByRole('dialog',{name:'Add skills',exact:true});await picker.waitFor();
  await picker.getByRole('button',{name:'Attach review-brief',exact:true}).click();
  await until(state,s=>s.attached_skills.atlas?.includes('review-brief'),'canonical attach');
  // A successful attach closes the picker itself once its canonical refetch lands, so the picker
  // may already be gone by now; clicking its Close button raced that refetch.
  await picker.waitFor({state:'hidden'});
  await loadout.getByRole('button',{name:'Edit review-brief',exact:true}).click();
  await editor.waitFor();assert.equal(await body.inputValue(),'Updated shared synthetic guidance','same shared editor from Loadout');
  await editor.getByRole('button',{name:'Cancel',exact:true}).click();
  await loadout.getByRole('button',{name:'Remove review-brief',exact:true}).click();
  await until(state,s=>!s.attached_skills.atlas.includes('review-brief'),'canonical detach');
  const final=await state();assert.deepEqual(final.unexpected,[]);assert.deepEqual(errors,[]);
  assert.equal(final.requests.filter(r=>r.method==='GET'&&r.path==='/me').length,1);
  assert.equal(final.requests.filter(r=>r.method==='GET'&&r.path==='/graph').length,2,'bootstrap and the one stream reset');assert.equal(final.sse_total,1);
  console.log('PASS production configuration: separate sparse saves, canonical refetch, failures/drafts, per-agent cache, pending discard, shared body editor, unchanged files, canonical attach/remove, supported-only controls and one bootstrap/SSE');
 }finally{await context.close();await browser.close();}
})().catch(e=>{console.error(e);process.exit(1);});
