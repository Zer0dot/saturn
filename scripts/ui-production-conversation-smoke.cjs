// Authenticated, compiled production adapters against isolated REST/SSE transport.
// Test data only. Never point the control interface at a live Saturn instance.
const assert=require('node:assert/strict');
const{chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8140/');
assert.ok(['127.0.0.1','localhost'].includes(base.hostname),'loopback test transport only');
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function until(read,predicate,label){const end=Date.now()+12000;do{const v=await read();if(predicate(v))return v;await sleep(50);}while(Date.now()<end);throw new Error(`Timed out: ${label}`);}
(async()=>{
 const browser=await chromium.launch({headless:true,...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
 const context=await browser.newContext({viewport:{width:1440,height:900},timezoneId:'UTC'});
 await context.routeWebSocket('**/ws',socket=>{socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));socket.onMessage(()=>{});});
 const control=async data=>{const r=await context.request.post(new URL('/__test/control',base).href,{data});assert.equal(r.status(),200);};
 const state=async()=>(await context.request.get(new URL('/__test/state',base).href)).json();
 const count=async(method,path)=>(await state()).requests.filter(r=>r.method===method&&r.path===path).length;
 const page=await context.newPage(),errors=[];page.on('pageerror',e=>errors.push(e.message));
 const select=async name=>{await page.locator('.ui-shell-agent-row').filter({hasText:name}).first().click();await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:name}).first().waitFor();};
 try{
  const callbacks=[{id:'test-question',asker:{kind:'agent',id:'atlas'},created_at:3,question:'Approve the test launch?',options:[],target_user_id:null,purpose:null},
   {id:'test-protected',asker:{kind:'agent',id:'atlas'},created_at:4,question:'Test protected value',options:[],target_user_id:'test-user',purpose:'mcp_credential'}];
  await control({reset:true,callbacks});const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);
  await page.locator('[data-production-ui="opt-in"]').waitFor();await select('Atlas');
  const needsHeading=page.locator('.ui-shell-needs > .ui-shell-section-toggle');
  await until(()=>needsHeading.getAttribute('aria-label'),v=>v==='Needs you · 2 requests','eligible request total');
  if(await needsHeading.getAttribute('aria-expanded')==='true')await needsHeading.click();
  assert.equal(await needsHeading.getAttribute('aria-expanded'),'false');
  assert.equal(await needsHeading.locator('.ui-shell-count').innerText(),'2','two requests from one agent, not one agent row');
  assert.equal(await page.locator('.ui-shell-swarm > .ui-shell-section-toggle .ui-shell-count').count(),0);
  await needsHeading.click();
  assert.equal(await needsHeading.getAttribute('aria-expanded'),'true');
  assert.equal(await needsHeading.locator('.ui-shell-count').count(),0,'expanded heading has no badge');
  await needsHeading.click();
  assert.equal(await needsHeading.locator('.ui-shell-count').innerText(),'2');
  const input=page.locator('.cv-composer-text');await input.fill('Unrelated Atlas draft');
  const ordinary=page.locator('.cv-request').filter({hasText:'Approve the test launch?'});await ordinary.waitFor();
  await ordinary.locator('textarea').fill('Synthetic ordinary answer');
  await control({fail_next:[{request:'POST /agents/atlas/priority'}]});
  await ordinary.getByRole('button',{name:'Submit answer',exact:true}).click();
  await ordinary.getByText(/Answer was not confirmed/).waitFor();
  assert.equal(await ordinary.locator('textarea').inputValue(),'Synthetic ordinary answer','answer failure retains draft');
  await ordinary.getByRole('button',{name:'Submit answer',exact:true}).click();
  await ordinary.waitFor({state:'hidden'});
  assert.equal(await count('POST','/agents/atlas/priority'),2,'one failed and one explicit retry; no automatic replay');
  assert.equal(await input.inputValue(),'Unrelated Atlas draft','callback submission cannot overwrite composer draft');

  const secure=page.locator('.cv-request').filter({hasText:'Provide this value in the protected form.'});
  await secure.getByRole('button',{name:'Provide securely',exact:true}).click();
  const dialog=page.getByRole('dialog',{name:'Protected credential request'});await dialog.waitFor();
  const secret='SYNTHETIC_PROTECTED_VALUE';await dialog.locator('input[type=password]').fill(secret);
  await dialog.getByRole('button',{name:'Submit securely',exact:true}).click();await dialog.waitFor({state:'hidden'});
  await until(state,s=>!s.callbacks.some(c=>c.id==='test-protected'),'protected callback settles');
  await until(()=>needsHeading.getAttribute('aria-label'),v=>v==='Needs you · 0 requests','all eligible requests answered');
  assert.equal(await needsHeading.locator('.ui-shell-count').count(),0,'collapsed zero has no badge');
  await needsHeading.click();
  assert.equal(await needsHeading.locator('.ui-shell-count').count(),0,'expanded zero has no badge');
  await needsHeading.click();
  assert.equal(await needsHeading.locator('.ui-shell-count').count(),0,'collapsed zero stays badge-free');
  assert.ok(!(await page.locator('.cv-transcript').innerText()).includes(secret),'credential not placed in transcript');
  assert.ok(!await page.evaluate(value=>JSON.stringify({...localStorage}).includes(value),secret),'credential not persisted');
  assert.ok(!JSON.stringify(await state()).includes(secret),'credential not logged by test transport/control evidence');

  // New-chat first submit creates once; a failed send retains the real UUID.
  await page.getByRole('button',{name:'New chat',exact:true}).click();
  await input.fill('Synthetic first message');
  await control({fail_next:[{request:'POST /agents/created-1/priority'}],delays:{'POST /agents':150}});
  await page.locator('.cv-send').dblclick();
  await page.getByText(/Send was not confirmed\. Agent and draft kept/).waitFor();
  assert.equal((await state()).created,1);
  assert.equal(await input.inputValue(),'Synthetic first message');
  await page.locator('.cv-send').click();
  await until(()=>count('POST','/agents/created-1/priority'),n=>n===2,'retry sends to retained UUID');
  await until(()=>input.inputValue(),v=>v==='','confirmed retry clears only captured draft');
  assert.equal((await state()).created,1,'send retry never creates another agent');
  assert.equal((await state()).inbox['created-1'].length,1,'one confirmed synthetic message');
  assert.equal(await page.locator('.cv-composer-text').count(),1);
  await select('Atlas');assert.equal(await input.inputValue(),'Unrelated Atlas draft');
  // The real request projection retains the approved short-height scroll boundary.
  await control({callbacks});await page.setViewportSize({width:320,height:480});await page.reload();
  await page.locator('[data-production-ui="opt-in"]').waitFor();await select('Atlas');
  await page.waitForFunction(()=>{
    const history=document.querySelector('.cv-transcript'),composer=document.querySelector('.cv-composer');
    return history && composer && getComputedStyle(history).overflowY==='auto' && getComputedStyle(composer).display==='flex';
  });
  // The approved Start→Chat grid transition is 650ms. Start the existing
  // 800ms settle window after styles apply, not at App/REST mount time.
  await sleep(800);
  const history=page.locator('.cv-transcript');
  // A blank answer intentionally disables Submit (including pointer hits).
  // Use a genuine valid draft before testing its enabled control geometry.
  await page.locator('.cv-request').filter({hasText:'Approve the test launch?'}).locator('textarea').fill('Compact synthetic answer');
  const geometry=await page.evaluate(()=>{
    const root=document.querySelector('.ui-conversation'),slot=document.querySelector('.ui-shell-conversation');
    return [root.scrollHeight-root.clientHeight,slot.scrollHeight-slot.clientHeight,slot.scrollTop];
  });assert.deepEqual(geometry,[0,0,0],'transcript is the sole bounded history scrollport');
  async function wheelToControl(button){
    // Enter reading mode and let its Jump row settle BEFORE placing the
    // pointer. On short screens that row changes the transcript track.
    await history.evaluate(node=>{node.scrollTop=0;});await sleep(150);
    const box=await history.boundingBox();await page.mouse.move(box.x+box.width/2,box.y+box.height/2);
    for(let step=0;step<150;step++){
      const hit=await button.evaluate(node=>{
        const r=node.getBoundingClientRect(),h=node.closest('.cv-transcript').getBoundingClientRect();
        const top=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
        return r.top>=h.top && r.bottom<=h.bottom && r.left>=h.left && r.right<=h.right &&
          top && (node===top || node.contains(top));
      });if(hit)return;
      await page.mouse.wheel(0,20);await sleep(20);
    }const diagnostic=await button.evaluate(node=>{
      const r=node.getBoundingClientRect(),h=node.closest('.cv-transcript'),b=h.getBoundingClientRect();
      return {button:r.toJSON(),history:b.toJSON(),top:h.scrollTop,height:h.scrollHeight,
        hit:document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)?.outerHTML};
    });throw new Error('Control not fully contained/hittable through actual transcript wheel: '+JSON.stringify(diagnostic));
  }
  await wheelToControl(page.locator('.cv-request').filter({hasText:'Approve the test launch?'}).getByRole('button',{name:'Submit answer',exact:true}));
  await wheelToControl(page.locator('.cv-request').filter({hasText:'Provide this value in the protected form.'}).getByRole('button',{name:'Provide securely',exact:true}));
  assert.equal(await page.locator('.ui-shell-conversation').evaluate(node=>node.scrollTop),0,'no parent scroll rescue');
  assert.deepEqual((await state()).unexpected,[]);assert.deepEqual(errors,[]);
  console.log('PASS production conversation transport: callback failure/retry, protected field isolation, create-once/send-only retry, unrelated drafts, one composer and compact request wheel containment');
 }finally{await context.close();await browser.close();}
})().catch(e=>{console.error(e);process.exit(1);});
