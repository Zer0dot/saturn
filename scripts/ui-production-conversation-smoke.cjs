// Authenticated, compiled production adapters against isolated REST/SSE transport.
// Test data only. Never point the control interface at a live Saturn instance.
const assert=require('node:assert/strict');
const{chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8140/');
assert.ok(['127.0.0.1','localhost'].includes(base.hostname),'loopback test transport only');
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
async function until(read,predicate,label){const end=Date.now()+12000;do{const v=await read();if(predicate(v))return v;await sleep(50);}while(Date.now()<end);throw new Error(`Timed out: ${label}`);}
async function checkComposerSizing(page){
  const input=page.locator('textarea.cv-composer-text');
  const height=()=>input.evaluate(e=>e.clientHeight);
  const single=await height();
  await input.fill('One\nTwo\nThree\n');
  await until(height,h=>h>single*2,'composer grows for multiline draft');
  await page.locator('.cv-resize').press('ArrowUp');
  const reset=page.locator('.cv-auto-size');await reset.waitFor();
  const manual=await height();
  await input.fill('Short');
  assert.equal(await height(),manual,'shortening a draft preserves manual sizing');
  await reset.click();
  await until(height,h=>h===single,'reset restores single line');
  if(await page.evaluate(()=>CSS.supports('field-sizing','content'))){
    // An embedding panel can narrow without a resize event or another edit.
    await input.fill('wrap '.repeat(32));
    const wide=await height();
    await input.evaluate(e=>e.style.width='390px');
    await until(height,h=>h>wide,'composer reflows without another edit');
    await input.evaluate(e=>e.style.removeProperty('width'));
    await until(height,h=>h===wide,'composer shrinks with restored width');

    // A classic scrollbar takes space from the transparent editor, not its mirror.
    const style=await page.addStyleTag({content:'textarea.cv-composer-text::-webkit-scrollbar { width: 17px }'});
    await input.fill('/ask '+'wrap '.repeat(96));
    await input.evaluate(e=>e.setSelectionRange(0,0));
    const panel=page.locator('.cv-composer-input');
    const widths=()=>input.evaluate(e=>({
      input:e.clientWidth, mirror:e.parentElement.querySelector('.cv-command-mirror').clientWidth,
      gutter:e.offsetWidth-e.clientWidth, top:e.scrollTop,
    }));
    await until(widths,v=>v.gutter===0 && v.input===v.mirror,'no initial scrollbar');
    await panel.evaluate(e=>e.style.width='330px');
    await until(widths,v=>v.gutter>0 && v.input===v.mirror && v.top===0,'mirror accounts for scrollbar at top');
    await panel.evaluate(e=>e.style.removeProperty('width'));
    await until(widths,v=>v.gutter===0 && v.input===v.mirror,'mirror releases scrollbar space');
    await style.evaluate(e=>e.remove());
  }
  await input.fill('');
  await until(height,h=>h===single,'clearing restores responsive minimum');
}
(async()=>{
 const browser=await chromium.launch({headless:true,ignoreDefaultArgs:["--hide-scrollbars"],...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
 const context=await browser.newContext({viewport:{width:1440,height:900},timezoneId:'UTC'});
 await context.routeWebSocket('**/ws',socket=>{socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));socket.onMessage(()=>{});});
 const control=async data=>{const r=await context.request.post(new URL('/__test/control',base).href,{data});assert.equal(r.status(),200);};
 const state=async()=>(await context.request.get(new URL('/__test/state',base).href)).json();
 const count=async(method,path)=>(await state()).requests.filter(r=>r.method===method&&r.path===path).length;
 const page=await context.newPage(),errors=[];page.on('pageerror',e=>errors.push(e.message));
 const select=async name=>{await page.locator('.ui-shell-agent-row').filter({hasText:name}).first().click();await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:name}).first().waitFor();};
 try{
  const callbacks=[{id:'test-question',asker:{kind:'agent',id:'atlas'},created_at:3,question:'Approve the test launch?',options:[],target_user_id:null,purpose:null},
   {id:'test-protected',asker:{kind:'agent',id:'atlas'},created_at:4,question:'Test protected value',options:[],target_user_id:'test-user',purpose:'mcp_credential'},
   {id:'test-refuse-card',asker:{kind:'agent',id:'atlas'},created_at:5,question:'Test protected card refusal',options:[],target_user_id:'test-user',purpose:'integration_credential'},
   {id:'test-refuse-dialog',asker:{kind:'agent',id:'atlas'},created_at:6,question:'Test protected dialog refusal',options:[],target_user_id:'test-user',purpose:'watcher_credential'}];
  await control({reset:true,callbacks});
  const seeded=(await state()).agents;
  const newcomer=(id,title)=>({...seeded.juniper,id,title});
  await control({agents:{...seeded,sable:newcomer('sable','Sable')},recent:[{agent_id:'sable'}]});const url=new URL(base);url.searchParams.set('ui-production','1');await page.goto(url.href);
  await page.locator('[data-production-ui="opt-in"]').waitFor();await select('Atlas');
  const needsHeading=page.locator('.ui-shell-needs > .ui-shell-section-toggle');
  await until(()=>needsHeading.getAttribute('aria-label'),v=>v==='Needs you · 4 requests','eligible request total');
  if(await needsHeading.getAttribute('aria-expanded')==='true')await needsHeading.click();
  assert.equal(await needsHeading.getAttribute('aria-expanded'),'false');
  assert.equal(await needsHeading.locator('.ui-shell-count').innerText(),'4','four requests from one agent, not one agent row');
  assert.equal(await page.locator('.ui-shell-swarm > .ui-shell-section-toggle .ui-shell-count').count(),0);
  await needsHeading.click();
  assert.equal(await needsHeading.getAttribute('aria-expanded'),'true');
  assert.equal(await needsHeading.locator('.ui-shell-count').count(),0,'expanded heading has no badge');
  await needsHeading.click();
  assert.equal(await needsHeading.locator('.ui-shell-count').innerText(),'4');
  await checkComposerSizing(page);
  const input=page.locator('.cv-composer-text');
  await input.fill('Unrelated Atlas draft');
  const ordinary=page.locator('.cv-request').filter({hasText:'Approve the test launch?'});await ordinary.waitFor();
  // The working status fills a reserved slot above pending requests: starting or stopping work never moves them.
  const requestTop=()=>ordinary.evaluate(node=>node.getBoundingClientRect().top);const settledTop=async()=>{let previous=await requestTop();for(let i=0;i<20;i++){await page.waitForTimeout(250);const next=await requestTop();if(next===previous)return next;previous=next;}throw new Error('request position never settled');};
  const restingTop=await settledTop();
  const atlasStatus=status=>control({events:[{name:'agent.status_changed',data:{type:'agent_status_changed',id:'atlas',status}}]});
  await atlasStatus('executing');const working=page.locator('.cv-working').filter({hasText:'Working…'});await working.waitFor();
  assert.equal(await page.locator('.cv-working').count(),1,'one working status');
  assert.ok(await working.evaluate(node=>node.getBoundingClientRect().bottom)<=restingTop,'working status sits above the request');
  assert.equal(await requestTop(),restingTop,'working status does not move the request');
  await atlasStatus('idle');await working.waitFor({state:'detached'});
  assert.equal(await requestTop(),restingTop,'idle status does not move the request');
  const regularRefuseGlyph=await ordinary.getByRole('button',{name:'Refuse to answer',exact:true}).textContent();
  await ordinary.locator('textarea').fill('Synthetic ordinary answer');
  await control({fail_next:[{request:'POST /agents/atlas/priority',status:422}]});
  await ordinary.getByRole('button',{name:'Submit answer',exact:true}).click();
  await ordinary.getByText(/Answer could not be submitted/).waitFor();
  assert.equal(await ordinary.locator('textarea').inputValue(),'Synthetic ordinary answer','answer failure retains draft');
  const answerRoute='**/agents/atlas/priority';
  const reserveRoute='**/agents/atlas/priority/reservations';
  const hold=async pattern=>{
   let receive;const held=new Promise(resolve=>{receive=resolve;});
   await page.route(pattern,route=>receive(route),{times:1});return {held};
  };
  const localEcho=text=>page.locator('.cv-human[data-message-id^="local-delivery-"]').filter({hasText:text});
  // Until history records a send, its one receipt row sits in the queue section;
  // a recorded message renders outside it.
  const receipt=text=>page.locator('.cv-queue-item').filter({hasText:text});
  const recorded=id=>page.locator(`.cv-transcript .cv-human[data-message-id="${id}"]:not(.cv-queue *)`);
  const assertPending=async text=>{
   await receipt(text).getByText('Pending',{exact:true}).waitFor();
   assert.equal(await page.locator('.cv-human').filter({hasText:text}).count(),1,'a send renders once');
   assert.equal(await receipt(text).getByRole('button').count(),0,'a pending receipt is not a removable queued message');
  };
  const assertLocalEcho=async text=>{
   const row=localEcho(text);await row.waitFor();assert.equal(await row.count(),1);
   await assertPending(text);
  };
  let receiveRetry;
  const heldRetry=new Promise(resolve=>{receiveRetry=resolve;});
  await page.route(answerRoute,route=>receiveRetry(route),{times:1});
  const answerReservation=await hold(reserveRoute);
  const submit=ordinary.getByRole('button',{name:'Submit answer',exact:true});
  await submit.click();
  const reservation=await answerReservation.held;
  await assertLocalEcho('Synthetic ordinary answer');
  assert.equal(await count('POST','/agents/atlas/priority'),1,'answer echo precedes actual POST');
  assert.deepEqual(reservation.request().postDataJSON(),{callback_id:'test-question'});
  await reservation.continue();
  const retry=await heldRetry;
  const published=await retry.fetch();
  assert.ok(published.ok());
  const accepted=await published.json();
  assert.equal(retry.request().postDataJSON().reservation_id,accepted.id,'reservation is bound before answer POST');
  await page.locator(`[data-message-id="${accepted.id}"]`).waitFor();
  assert.equal(await localEcho('Synthetic ordinary answer').count(),0,'SSE adopts the reserved row before the response');
  assert.equal(await submit.isDisabled(),true,'held answer still prevents a second submit');
  assert.equal(await ordinary.getByText('Submitting answer…',{exact:true}).count(),0);
  await retry.fulfill({response:published});
  await ordinary.waitFor({state:'hidden'});
  const answerBubble=page.locator(`.cv-transcript [data-message-id="${accepted.id}"]`);
  await answerBubble.getByText('Synthetic ordinary answer',{exact:true}).waitFor();
  await assertPending('Synthetic ordinary answer');
  await control({events:[{name:'agent.history_updated',data:{type:'agent_history_updated',agent_id:'atlas',entry:{
   role:'user',from:'user:test-user:Test operator',origin:'user',msg_type:'callback_response',seq:3,
   created_at:4,message_id:accepted.id,content:'Canonical ordinary answer',
  }}}]});
  await answerBubble.getByText('Canonical ordinary answer',{exact:true}).waitFor();
  assert.equal(await answerBubble.count(),1,'history replaces the accepted reply by id');
  assert.equal(await recorded(accepted.id).count(),1);
  assert.equal(await page.locator('.cv-queue').count(),0,'recorded answers leave the queue');
  assert.equal(await count('POST','/agents/atlas/priority'),2,'one failed and one explicit retry; no automatic replay');
  assert.equal(await input.inputValue(),'Unrelated Atlas draft','callback submission cannot overwrite composer draft');

  const cardRefusal=page.locator('[data-request-id="test-refuse-card"]');
  const refuse=cardRefusal.getByRole('button',{name:'Refuse to answer',exact:true});
  assert.equal(await refuse.textContent(),regularRefuseGlyph);
  await control({fail_next:[{request:'POST /agents/atlas/callbacks/test-refuse-card/decline-credential'}]});
  await refuse.click();
  await cardRefusal.getByText(/Refusal was not confirmed/).waitFor();
  assert.ok((await state()).callbacks.some(c=>c.id==='test-refuse-card'),'unconfirmed refusal stays pending');
  await refuse.click();
  await cardRefusal.waitFor({state:'detached'});

  const dialogRefusal=page.locator('[data-request-id="test-refuse-dialog"]');
  const dialog=page.getByRole('dialog',{name:'Protected credential request'});
  await dialogRefusal.getByRole('button',{name:'Provide securely',exact:true}).click();
  await dialog.getByRole('button',{name:'Close Protected credential request',exact:true}).click();
  await dialog.waitFor({state:'hidden'});
  await dialogRefusal.waitFor();
  assert.equal(await count('POST','/agents/atlas/callbacks/test-refuse-dialog/decline-credential'),0,'close is not refusal');
  await dialogRefusal.getByRole('button',{name:'Provide securely',exact:true}).click();
  const discarded='SYNTHETIC_DISCARDED_CREDENTIAL';
  await dialog.locator('input[type=password]').fill(discarded);
  const sent=page.waitForRequest(r=>r.method()==='POST'&&r.url().endsWith('/test-refuse-dialog/decline-credential'));
  await dialog.getByRole('button',{name:'Refuse to answer',exact:true}).click();
  assert.equal((await sent).postData(),null,'refusal does not send the typed value or a placeholder');
  await dialog.waitFor({state:'hidden'});
  await dialogRefusal.waitFor({state:'detached'});
  const refusals=(await state()).inbox.atlas.filter(message=>message.callback_id?.startsWith('test-refuse-'));
  assert.equal(refusals.length,2);
  assert.ok(refusals.every(message=>message.msg_type==='callback_response'));
  assert.ok(!JSON.stringify(await state()).includes(discarded));
  assert.ok(!await page.evaluate(value=>JSON.stringify({...localStorage}).includes(value),discarded));
  assert.equal(await count('POST','/agents/atlas/priority'),2,'neither refusal uses credential submission');

  const secure=page.locator('[data-request-id="test-protected"]');
  await secure.getByRole('button',{name:'Provide securely',exact:true}).click();
  await dialog.waitFor();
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
  assert.equal(await page.locator('.cv-transcript').getByText(/credential redacted/i).count(),0,'protected receipt not projected before history');
  assert.ok(!await page.evaluate(value=>JSON.stringify({...localStorage}).includes(value),secret),'credential not persisted');
  assert.ok(!JSON.stringify(await state()).includes(secret),'credential not logged by test transport/control evidence');
  assert.equal(await count('POST','/agents/atlas/priority/reservations'),2,'protected answers and refusals never reserve or echo');

  // New-chat first submit creates once; a failed send retains the real UUID.
  await page.getByRole('button',{name:'New chat',exact:true}).click();
  await input.fill('Synthetic first message');
  await control({fail_next:[{request:'POST /agents/created-1/priority',status:422}],delays:{'POST /agents':150}});
  await page.locator('.cv-send').dblclick();
  await page.getByText(/Message could not be sent\. Draft kept/).waitFor();
  assert.equal((await state()).created,1);
  assert.equal(await input.inputValue(),'Synthetic first message');
  await page.locator('.cv-send').click();
  await until(()=>count('POST','/agents/created-1/priority'),n=>n===2,'retry sends to retained UUID');
  await until(()=>input.isEditable(),Boolean,'confirmed retry unlocks the composer');
  assert.equal(await input.inputValue(),'','confirmed retry clears only captured draft');
  assert.equal((await state()).created,1,'send retry never creates another agent');
  assert.equal((await state()).inbox['created-1'].length,1,'one confirmed synthetic message');
  assert.equal(await page.locator('.cv-composer-text').count(),1);
  await select('Atlas');assert.equal(await input.inputValue(),'Unrelated Atlas draft');
  // Composer footer controls sit over the textarea's last line and must take the pointer there.
  const hits=await page.evaluate(()=>['.cv-priority input','.cv-priority','.cv-send','.cv-file-picker'].map(selector=>{
    const node=document.querySelector(selector),r=node.getBoundingClientRect(),top=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
    return Boolean(top)&&(top===node||node.contains(top));
  }));
  assert.deepEqual(hits,[true,true,true,true],'Priority, its label, send and attach are pointer targets');
  assert.equal(await page.locator('.cv-priority').evaluate(node=>getComputedStyle(node).cursor),'pointer');
  const priority=page.locator('.cv-priority input');
  assert.equal(await priority.isChecked(),true,'priority defaults on');
  await priority.click();assert.equal(await priority.isChecked(),false,'mouse turns priority off');
  await priority.press('Space');assert.equal(await priority.isChecked(),true,'keyboard turns priority on');
  await priority.press('Space');assert.equal(await priority.isChecked(),false,'keyboard turns priority off');
  const prioritySends=await count('POST','/agents/atlas/priority');
  await input.fill('Synthetic normal message');await page.locator('.cv-send').click();
  await until(()=>count('POST','/agents/atlas/inbox'),n=>n===1,'priority off sends a normal message');
  assert.equal(await count('POST','/agents/atlas/priority'),prioritySends,'priority off never uses the priority route');
  await until(()=>input.inputValue(),v=>v==='','normal send clears the draft');
  assert.equal(await priority.isChecked(),false,'priority stays off after sending');
  await page.locator('.cv-priority').click({position:{x:(await page.locator('.cv-priority').boundingBox()).width-4,y:6}});
  assert.equal(await priority.isChecked(),true,'label text turns priority back on');
  let receivePriority;
  const heldPriority=new Promise(resolve=>{receivePriority=resolve;});
  await page.route(answerRoute,route=>receivePriority(route),{times:1});
  await input.fill('Synthetic rewound send');
  await page.locator('.cv-send').click();
  const priorityPost=await heldPriority;
  const lateResponse=await priorityPost.fetch();
  const lateReceipt=await lateResponse.json();
  const lateBubble=page.locator(`.cv-transcript [data-message-id="${lateReceipt.id}"]`);
  await control({events:[
   {name:'agent.history_updated',data:{type:'agent_history_updated',agent_id:'atlas',entry:{
    origin:'user',role:'user',from:'user:test-user:Test operator',msg_type:'standard',seq:4,
    created_at:5,message_id:lateReceipt.id,content:'Synthetic rewound send',
   }}},
   {name:'message.processed',data:{type:'message_processed',agent_id:'atlas',id:lateReceipt.id}},
  ]});
  await recorded(lateReceipt.id).waitFor();
  await control({events:[{name:'agent.history_reverted',data:{type:'history_reverted',agent_id:'atlas',from_seq:4,deleted:1}}]});
  await lateBubble.waitFor({state:'detached'});
  await priorityPost.fulfill({response:lateResponse});
  await until(()=>input.isEditable(),Boolean,'late success unlocks composer');
  assert.equal(await input.inputValue(),'','late success still clears captured draft');
  assert.equal(await lateBubble.count(),0,'an old 201 never resurrects rewound history');
  const priorityReserve=await hold(reserveRoute), lostPost=await hold(answerRoute);
  const lostText='Synthetic history-first lost response';
  await input.fill(lostText);await page.locator('.cv-send').click();
  const reservedSend=await priorityReserve.held;
  await assertLocalEcho(lostText);
  assert.equal(await input.inputValue(),'','composer visually clears while the captured draft is locked');
  assert.equal(await input.isEditable(),false);
  await reservedSend.continue();
  const lost=await lostPost.held;
  const reservedId=lost.request().postDataJSON().reservation_id;
  const historyFirst=recorded(reservedId);
  // Emulate successful commit/history publication when the POST response and
  // message.sent are both lost. Identical text from another ID cannot adopt it.
  const asHistory=(id,seq)=>({name:'agent.history_updated',data:{type:'agent_history_updated',agent_id:'atlas',entry:{
    origin:'user',role:'user',from:'user:test-user:Test operator',msg_type:'standard',seq,
    created_at:seq,message_id:id,content:lostText,
  }}});
  await control({events:[asHistory('unrelated-equal-text',5)]});
  await page.locator('[data-message-id="unrelated-equal-text"]').waitFor();
  assert.equal(await receipt(lostText).count(),1,'equal text is not accepted as identity');
  await control({events:[asHistory(reservedId,6)]});
  await historyFirst.waitFor();
  assert.equal(await receipt(lostText).count(),0,'exact history adopts echo before response');
  await lost.abort('connectionreset');
  await until(()=>input.isEditable(),Boolean,'lost response with canonical delivery unlocks composer');
  assert.equal(await input.inputValue(),'','known canonical delivery clears its own draft');
  assert.equal(await historyFirst.count(),1);
  assert.equal(await page.getByText(/Delivery not confirmed/).count(),0);

  const lostWithoutEvidence=await hold(answerRoute);
  const uncertain='Synthetic transport loss without evidence';
  await input.fill(uncertain);await page.locator('.cv-send').click();
  const timeout=await lostWithoutEvidence.held;await assertPending(uncertain);
  await timeout.abort('connectionreset');
  await page.getByText(/Delivery not confirmed/).waitFor();
  assert.equal(await input.inputValue(),uncertain,'unconfirmed delivery restores draft without replaying');
  await page.getByRole('button',{name:'Dismiss',exact:true}).click();
  await receipt(uncertain).waitFor({state:'detached'});
  for (const editAfterLoss of [false,true]) {
   const staleText=`Synthetic loss before canonical ${editAfterLoss?'edited':'untouched'}`;
   const lostFirst=await hold(answerRoute);
   await input.fill(staleText);await page.locator('.cv-send').click();
   const post=await lostFirst.held;const id=post.request().postDataJSON().reservation_id;
   await assertPending(staleText);await post.abort('connectionreset');
   await page.getByText(/Delivery not confirmed/).waitFor();
   assert.equal(await input.inputValue(),staleText);
   if(editAfterLoss) {
    await input.fill('intervening draft edit');
    await input.fill(staleText); // An edit away and back is not the old draft ownership.
   }
   const event=asHistory(id,editAfterLoss?8:7);event.data.entry.content=staleText;
   await control({events:[event]});
   await recorded(id).waitFor();
   await receipt(staleText).waitFor({state:'detached'});
   if(editAfterLoss) assert.equal(await input.inputValue(),staleText,'late confirmation does not clear an ABA-edited draft');
   else await until(()=>input.inputValue(),v=>v==='','late confirmation clears the unchanged restored draft');
  }

  const conflicting=await hold(answerRoute);
  const rejectedText='Synthetic draft with colliding reserved ID';
  await input.fill(rejectedText);await page.locator('.cv-send').click();
  const conflict=await conflicting.held;const conflictId=conflict.request().postDataJSON().reservation_id;
  const existing=asHistory(conflictId,9);existing.data.entry.content='Existing canonical message from the same sender';
  await control({events:[existing]});
  const existingBubble=recorded(conflictId);
  await existingBubble.waitFor();
  await conflict.fulfill({status:409,contentType:'application/json',body:JSON.stringify({code:'reservation_collision',error:'Reserved message ID already exists'})});
  await page.getByText(/Message could not be sent/).waitFor();
  assert.equal(await input.inputValue(),rejectedText,'explicit 409 owns the outcome even after seeing the conflicting ID');
  assert.equal(await existingBubble.count(),1,'conflicting canonical message remains visible');

  const heldRewindReservation=await hold(reserveRoute);
  const noWrite='Synthetic rewind before reservation completes';
  await input.fill(noWrite);await page.locator('.cv-send').click();
  const abandoned=await heldRewindReservation.held;await localEcho(noWrite).waitFor();
  const beforeRewindPost=await count('POST','/agents/atlas/priority');
  await control({events:[{name:'agent.history_reverted',data:{type:'history_reverted',agent_id:'atlas',from_seq:9,deleted:1}}]});
  await localEcho(noWrite).waitFor({state:'detached'});
  await abandoned.continue();
  await until(()=>input.isEditable(),Boolean,'rewind abandons only its unclaimed reservation');
  assert.equal(await input.inputValue(),noWrite);
  assert.equal(await count('POST','/agents/atlas/priority'),beforeRewindPost,'no final POST after rewind overtakes reservation');

  const restFirst=await hold(answerRoute);
  await input.fill('Synthetic REST-first confirmation');await page.locator('.cv-send').click();
  const restRoute=await restFirst.held;const restId=restRoute.request().postDataJSON().reservation_id;
  const restRow={id:restId,sender:{kind:'user',id:'test-user'},to_agent:'atlas',msg_type:'standard',urgency:'priority',payload:'Synthetic REST-first confirmation',processed:false,created_at:7,attachments:[],callback_id:null};
  // The runtime stores a send before it answers, so receipts can already see it.
  const {inbox}=await state();await control({inbox:{...inbox,atlas:[...inbox.atlas,restRow]}});
  await restRoute.fulfill({status:201,contentType:'application/json',body:JSON.stringify(restRow)});
  const restBubble=page.locator(`.cv-human[data-message-id="${restId}"]`);
  await restBubble.waitFor();assert.equal(await localEcho(restRow.payload).count(),0);
  await control({events:[{name:'message.sent',data:{type:'message_sent',...restRow,to:'atlas'}}]});
  await until(()=>restBubble.count(),n=>n===1,'late SSE preserves exact receipt identity');
  // A chat opened mid-stream starts with the text so far, then takes live chunks.
  const chat=(name,data)=>({name:`agent.${name}`,data:{type:`agent_${name}`,agent_id:'juniper',...data}});
  const answers=()=>page.locator('.cv-assistant .cv-markdown').allInnerTexts().then(texts=>texts.map(text=>text.trim()));
  const shows=(expected,label)=>until(answers,texts=>JSON.stringify(texts)===JSON.stringify(expected),label);
  const setStatus=async statuses=>{const {agents}=await state();for(const [id,status] of Object.entries(statuses))agents[id].status=status;return agents;};
  const subscribed=(ids,label)=>until(state,s=>JSON.stringify(s.subscriptions)===JSON.stringify([ids]),label);
  await subscribed(['atlas','created-1','sable'],'opened and Recent chats are subscribed, an unopened one is not');
  await control({agents:await setStatus({juniper:'executing'}),events:[
   {name:'agent.status_changed',data:{type:'agent_status_changed',id:'juniper',status:'executing'}},
   chat('stream_chunk',{content:'Synthetic text '}),chat('stream_chunk',{content:'so far.'})]});
  await select('Juniper');
  await shows(['Synthetic text so far.'],'text streamed before the chat opened');
  await subscribed(['atlas','created-1','juniper','sable'],'opened chats stay subscribed');
  await control({events:[chat('stream_chunk',{content:' Next chunk.'})]});
  await shows(['Synthetic text so far. Next chunk.'],'live chunks follow the snapshot');

  const needs=expected=>until(()=>page.locator('.ui-shell-needs .ui-shell-request-row').evaluateAll(rows=>rows.map(row=>row.title)),
   titles=>JSON.stringify(titles)===JSON.stringify(expected),`needs you: ${expected}`);
  await control({events:[{name:'agent.ask_user',data:{type:'agent_ask_user',agent_id:'juniper',agent_title:'Juniper',
   callback_id:'answered-unseen',question:'Answered during the lag?',options:[],sub_questions:[],target_user:null,purpose:null}}]});
  await needs(['Juniper · 1 requests']);

  // A lag loses events in place: the same connection resyncs from REST, and
  // asks for its chats again until the server takes the request.
  const beforeLag=await state();
  const atlasWorking=page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().locator('.ui-shell-avatar-working').first();
  assert.equal(await atlasWorking.count(),0);
  const missedRow={role:'assistant',from:'juniper',seq:1,created_at:8,content:'Synthetic row lost to the lag'};
  await control({agents:await setStatus({atlas:'executing'}),history:{...beforeLag.history,juniper:[missedRow]},
   callbacks:[{id:'asked-unseen',asker:{kind:'agent',id:'atlas'},created_at:8,question:'Asked during the lag?',options:[],target_user_id:null,purpose:null}],
   fail_next:[{request:'PUT /events/subscriptions'}],lag:true});
  await atlasWorking.waitFor();
  await needs(['Atlas · 1 requests']);
  await shows([missedRow.content,'Synthetic text so far. Next chunk.'],'transcript recovers with the live text once');
  const finalRow={role:'assistant',from:'juniper',seq:2,created_at:9,content:'Synthetic text so far. Next chunk. Done.'};
  await control({events:[chat('stream_chunk',{content:' Done.'}),chat('stream_end',{}),chat('history_updated',{entry:finalRow})]});
  await shows([missedRow.content,finalRow.content],'the recorded row replaces the live text');
  const afterLag=await state();
  assert.deepEqual(afterLag.fail_next,[],'the first request after the lag was refused');
  assert.deepEqual([afterLag.sse_total,afterLag.sse_active],[beforeLag.sse_total,1],'a lag needs no new EventSource');
  for(const path of ['/dispatcher/status','/auth/codex/status','/agents/juniper/asked-questions']){
   const reads=s=>s.requests.filter(r=>r.method==='GET'&&r.path===path).length;
   assert.ok(reads(afterLag)>reads(beforeLag),`a lag re-reads ${path}`);
  }
  await subscribed(['atlas','created-1','juniper','sable'],'the whole set is subscribed again');

  // An event can name an agent that the graph read in flight predates. The
  // newcomer still appears, and a second read brings its real status.
  const known=await setStatus({atlas:'idle',juniper:'idle'}),late=newcomer('late','Late');
  const graphReads=await count('GET','/graph');
  await control({agents:{...known,late:{...late,status:'executing'}},recent:[{agent_id:'late'}],delays:{'GET /graph':1000},
   responses:{'GET /graph':{body:{nodes:[...Object.values(known),late],edges:[]}}},lag:true});
  await until(()=>count('GET','/graph'),n=>n===graphReads+1,'the lag reads the graph');
  await control({delays:{},responses:{},events:[{name:'agent.status_changed',data:{type:'agent_status_changed',id:'late',status:'executing'}}]});
  await page.locator('.ui-shell-agent-row').filter({hasText:'Late'}).first().locator('.ui-shell-avatar-working').first().waitFor();
  assert.equal(await count('GET','/graph'),graphReads+2,'one more read, not a loop');
  await subscribed(['atlas','created-1','juniper','late'],'Recent is read again after a lag');

  // A dropped stream reconnects under a new id and recovers the same way.
  const beforeDrop=await state();
  const droppedRow={role:'assistant',from:'juniper',seq:3,created_at:10,content:'Synthetic row lost to the drop'};
  await control({history:{...beforeDrop.history,juniper:[...beforeDrop.history.juniper,droppedRow]},drop:true});
  await until(state,s=>s.sse_total===beforeDrop.sse_total+1&&s.sse_active===1,'the browser reconnects');
  await subscribed(['atlas','created-1','juniper','late'],'the new connection takes over the set');
  await shows([missedRow.content,finalRow.content,droppedRow.content],'transcript recovers after the reconnect');
  await control({agents:await setStatus({late:'idle'})});
  // The real request projection retains the approved short-height scroll boundary.
  await control({callbacks:callbacks.filter(callback=>!callback.id.startsWith('test-refuse-'))});await page.setViewportSize({width:320,height:480});await page.reload();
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
  await wheelToControl(page.locator('[data-request-id="test-protected"]').getByRole('button',{name:'Provide securely',exact:true}));
  assert.equal(await page.locator('.ui-shell-conversation').evaluate(node=>node.scrollTop),0,'no parent scroll rescue');
  assert.deepEqual((await state()).unexpected,[]);assert.deepEqual(errors,[]);
  console.log('PASS production conversation transport: mid-stream open, in-place lag recovery, pre-acceptance echoes, exact publication order, rewind fencing, lost acknowledgments, callback retry, protection, normal queue, and compact layout');
 }finally{await context.close();await browser.close();}
})().catch(e=>{console.error(e);process.exit(1);});
