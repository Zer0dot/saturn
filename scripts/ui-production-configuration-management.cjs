// Real same-head lifecycle and optional pre-create configuration, no REST mocks.
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const crypto = require('node:crypto');
const {holdRealResponse} = require('./ui-held-response.cjs');
const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
const {withResponse, withResponses, withEvent} = require('./ui-observe-response.cjs');
module.exports.runManagementConfiguration = async ({page, api, check, until, settings, open, category, close, output}) => {
  const precreate = () => page.locator('#production-precreate-dialog');
  const management = () => settings().locator('#settings-agent-management');
  // #512: management results are expiring notices in the shared stack; the old
  // dismiss-only status panel must never reappear.
  const results = () => page.locator('[data-toast-host] [data-toast-id]');
  const resultText = async () => (await results().allInnerTexts()).join('\n');
  const legacyPanel = () => page.locator('.production-management-feedback');
  const created = [];
  const avatarHit = async (avatar, buttonName='SAVE') => avatar.getByRole('button',{name:buttonName,exact:true}).evaluate(button=>{
    const rect=button.getBoundingClientRect();
    const hit=document.elementFromPoint(rect.x+rect.width/2,rect.y+rect.height/2);
    return {dialog:button.closest('dialog')?.id, modal:button.closest('dialog')?.matches(':modal'),
      hit:hit?.tagName, hitId:hit?.id, hittable:!!hit && button.contains(hit)};
  });
  // Tier names are Settings selectors, not valid agent override values.
  const pinnedModel = (await api('GET', 'settings/tier-models')).normal;
  assert(pinnedModel, 'configured normal tier must resolve to an actual model value');
  const newDraft = async () => {
    if (await settings().count()) { await close(); await settings().waitFor({state:'detached'}); }
    await page.locator('body').focus(); await page.keyboard.press('c');
    await precreate().waitFor({state:'visible'});
  };
  // Manage agents is a list plus inspector (#468): each agent's list row carries
  // its status and bulk checkbox; its actions render only in the selected
  // agent's inspector.
  const listRow = id => management().locator(`[id="settings-agents-row-${id}"]`);
  // `has` is matched inside each item, so the row locator must be relative (page-rooted
  // management() would require the dialog inside the item and match nothing).
  const checkbox = id => management().locator('.settings-split-item')
    .filter({has:page.locator(`[id="settings-agents-row-${id}"]`)}).getByRole('checkbox');
  const inspector = id => management().locator(`[data-management-agent="${id}"]`);
  const inspect = async id => {await listRow(id).click();await inspector(id).waitFor({state:'visible'});return inspector(id);};
  const closeResults = async () => {
    for(const notice of await results().all())
      await notice.getByRole('button',{name:'Dismiss notification',exact:true}).click({timeout:4000}).catch(()=>{});
    await until(()=>results().count(),count=>count===0,'notifications dismissed or expired');
    assert.equal(await legacyPanel().count(),0,'no permanent management status panel');
  };
  const manage = async () => {
    await open(); await category('Manage agents');
    await management().waitFor({state:'visible'});
  };
  const confirmAction = async (label, paths, {cancelFirst=false, held=false}={}) => {
    const button=management().locator('button.ui-inline-confirm').filter({hasText:label});
    assert.equal(await button.count(),1,`one inline ${label} control`);
    const writes=[];
    const track=request=>{
      const url=new URL(request.url());
      if(request.method()==='POST' && url.pathname.startsWith('/api/v1/agents/'))writes.push(url.pathname);
    };
    page.on('request',track);
    try {
      const arm=async()=>{
        await button.scrollIntoViewIfNeeded();
        const box=await button.boundingBox();assert(box,'inline control has a box');
        const point={x:box.x+box.width/2,y:box.y+box.height/2};
        assert(await button.evaluate((node,point)=>node.contains(document.elementFromPoint(point.x,point.y)),point),'inline control receives the pointer');
        const started=Date.now();await page.mouse.click(point.x,point.y);
        await until(()=>button.getAttribute('data-confirm-armed'),value=>value==='true','first activation arms inline');
        assert.equal(await button.getAttribute('data-confirm-ready'),'false');
        assert.equal(await button.getAttribute('aria-label'),'Confirm');
        assert.equal(await button.getAttribute('aria-disabled'),'true');
        assert.deepEqual(writes,[],'first activation sends no mutation');
        await page.mouse.click(point.x,point.y);
        assert.deepEqual(writes,[],'rapid second activation sends no mutation');
        return {box,point,started};
      };
      if(cancelFirst){
        await arm();await button.press('Escape');
        await until(()=>button.getAttribute('data-confirm-armed'),value=>value==='false','Escape cancels inline confirmation');
        assert.deepEqual(writes,[],'cancel sends no mutation');
      }
      const {box,point,started}=await arm();
      await until(()=>button.getAttribute('data-confirm-ready'),value=>value==='true','inline confirmation waits for its 1000 ms gate');
      assert(Date.now()-started>=1000,'confirmation cannot become ready before 1000 ms');
      assert.deepEqual(writes,[],'elapsed time alone sends no mutation');
      const armedBox=await button.boundingBox();assert(armedBox);
      for(const key of ['x','y','width','height'])assert(Math.abs(armedBox[key]-box[key])<=2,`inline ${key} is unchanged`);
      assert(await button.evaluate((node,point)=>node.contains(document.elementFromPoint(point.x,point.y)),point),'same pointer still hits the same action');
      let responses=[];
      if(held){
        await page.mouse.click(point.x,point.y);
        await until(()=>writes.length,count=>count===paths.length,'held operation dispatched once');
      }else{
        responses=await withResponses(page,paths.map(path=>response=>response.request().method()==='POST' && new URL(response.url()).pathname===path),()=>page.mouse.click(point.x,point.y));
        for(const response of responses)assert(response.ok(),'confirmed management response succeeded');
      }
      assert.deepEqual([...writes].sort(),[...paths].sort(),'only the exact confirmed mutations were sent once');
      return responses;
    }finally{page.off('request',track);}
  };
  try {
    await check('pre-create optional overrides use sole creator and explicit Create sends no message',async()=>{
      await newDraft();
      await page.locator('#production-precreate-title').fill('UI configured agent');
      await page.locator('#production-precreate-prompt').fill('UI pre-create instructions');
      await page.locator('#production-precreate-model').selectOption(pinnedModel);
      await page.locator('#production-precreate-effort').selectOption('low');
      let writes=0,messages=0,createdBody;
      const track=request=>{const path=new URL(request.url()).pathname;if(request.method()==='POST' && path==='/api/v1/agents'){writes++;createdBody=request.postDataJSON();}if(request.method()==='POST' && /\/agents\/[^/]+\/(?:messages|priority|inbox)$/.test(path))messages++;};
      page.on('request',track);
      try {
        const createdResponse=await withResponse(page,response=>new URL(response.url()).pathname==='/api/v1/agents' && response.request().method()==='POST',
          ()=>precreate().getByRole('button',{name:'Create agent without message',exact:true}).click());
        const body=await createdResponse.json();assert(createdResponse.ok(),JSON.stringify(body));assert(body.id);created.push(body.id);
        await precreate().waitFor({state:'detached'});
        assert.equal(writes,1);assert.equal(messages,0);
        assert.deepEqual(Object.fromEntries(['title','system_prompt','model','reasoning_effort'].map(key=>[key,createdBody[key]])),{title:'UI configured agent',system_prompt:'UI pre-create instructions',model:pinnedModel,reasoning_effort:'low'});
        const saved=await api('GET',`agents/${body.id}`);assert.equal(saved.system_prompt,'UI pre-create instructions');assert.equal(saved.model,pinnedModel);assert.equal(saved.reasoning_effort,'low');
      } finally {page.off('request',track);}
    });
    await check('create collision retains draft; sparse defaults omitted independently on retry',async()=>{
      await newDraft();await page.locator('#production-precreate-title').fill('UI configured agent');
      const denied=await withResponse(page,response=>new URL(response.url()).pathname==='/api/v1/agents' && response.request().method()==='POST',
        ()=>precreate().getByRole('button',{name:'Create agent without message',exact:true}).click());assert.equal(denied.status(),409);
      assert.equal(await page.locator('#production-precreate-title').inputValue(),'UI configured agent');
      await page.locator('#production-precreate-title').fill('UI configured second');
      const response=await withResponse(page,response=>new URL(response.url()).pathname==='/api/v1/agents' && response.request().method()==='POST',
        ()=>precreate().getByRole('button',{name:'Create agent without message',exact:true}).click());
      const posted=response.request().postDataJSON();const body=await response.json();assert(response.ok(),JSON.stringify(body));assert(body.id);created.push(body.id);
      assert(!Object.hasOwn(posted,'model'));assert(!Object.hasOwn(posted,'reasoning_effort'));assert(!Object.hasOwn(posted,'system_prompt'));
      await precreate().waitFor({state:'detached'});
    });
    await check('configured first Send keeps overrides and uses one create plus one real-id priority message',async()=>{
      await newDraft();
      await page.locator('#production-precreate-title').fill('UI configured first send');
      await page.locator('#production-precreate-prompt').fill('UI first-send instructions');
      await page.locator('#production-precreate-model').selectOption(pinnedModel);
      await page.locator('#production-precreate-effort').selectOption('low');
      await precreate().getByRole('button',{name:'Keep draft and close',exact:true}).click();
      await precreate().waitFor({state:'detached'});
      const marker='UI lifecycle configured first send.';
      const requests=[];
      const track=request=>{
        const path=new URL(request.url()).pathname;
        if(request.method()==='POST' && (path==='/api/v1/agents' || /\/agents\/[^/]+\/(?:messages|priority|inbox)$/.test(path))) requests.push(path);
      };
      page.on('request',track);
      try{
        const [createdResponse,sentResponse]=await withResponses(page,[
          response=>response.request().method()==='POST' && new URL(response.url()).pathname==='/api/v1/agents',
          response=>response.request().method()==='POST' && /\/agents\/[^/]+\/(?:messages|priority|inbox)$/.test(new URL(response.url()).pathname),
        ],async()=>{await page.locator('.cv-composer-text').fill(marker);await page.locator('.cv-send').click();});
        const agent=await createdResponse.json();assert(createdResponse.ok(),JSON.stringify(agent));
        assert(agent.id);created.push(agent.id);
        assert(sentResponse.ok());
        assert.equal(new URL(sentResponse.url()).pathname,`/api/v1/agents/${agent.id}/priority`);
        const message=await sentResponse.json();assert(message.id);
        await until(()=>api('GET',`agents/${agent.id}/inbox?include_processed=true`),rows=>rows.some(row=>row.id===message.id && row.to_agent===agent.id && row.processed),'configured first send processed by real backend');
        const text=row=>typeof row.content==='string'?row.content:(Array.isArray(row.content)?row.content:[row.content]).map(part=>part?.Text || part?.text || '').join('\n');
        const reply='Runtime reply retained for: '+marker;
        await until(()=>api('GET',`agents/${agent.id}/history?limit=100&order=asc`),rows=>rows.some(row=>row.role.toLowerCase()==='assistant' && text(row).includes(reply)),'configured first-send reply persisted');
        await until(()=>page.locator('.cv-transcript').innerText(),text=>text.includes(reply),'configured first-send reply rendered');
        assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${message.id}"]`).count(),1);
        assert.deepEqual(requests,['/api/v1/agents',`/api/v1/agents/${agent.id}/priority`]);
        const posted=createdResponse.request().postDataJSON();
        const saved=await api('GET',`agents/${agent.id}`);
        const expected={title:'UI configured first send',system_prompt:'UI first-send instructions',model:pinnedModel,reasoning_effort:'low'};
        for(const [key,value] of Object.entries(expected)){assert.equal(posted[key],value);assert.equal(saved[key],value);}
      }finally{page.off('request',track);}
    });
    await check('avatar saves cropped and original uploads, removes fields, and fences a held old modal',async()=>{
      assert(created[1], 'successful second pre-create fixture required for avatar proof');const id=created[1];
      if(await settings().count()){await close();await settings().waitFor({state:'detached'});}
      const headerEdit=()=>page.locator('.ui-shell-header-avatar-edit');
      await page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first().click();
      await until(()=>page.locator('.cv-transcript').getAttribute('id'),value=>value===`production-history-${id}`,'chat avatar target selected');
      let completed=false;
      try {
      const avatar=()=>page.locator(`#avatar-editor-${id}`);
      const image=Buffer.from(await page.evaluate(()=>{const canvas=document.createElement('canvas');canvas.width=64;canvas.height=64;const context=canvas.getContext('2d');context.fillStyle='#345abc';context.fillRect(0,0,64,64);return canvas.toDataURL('image/png').split(',')[1];}),'base64');
      const pick=async()=>{const chooser=await withEvent(page,'filechooser',()=>true,()=>avatar().getByRole('button',{name:'UPLOAD IMAGE',exact:true}).click());await chooser.setFiles({name:'avatar.png',mimeType:'image/png',buffer:image});await until(()=>avatar().getByRole('button',{name:'SAVE',exact:true}).isEnabled(),Boolean,'crop image decoded');};
      const pencil=await require('./ui-production-avatar-target-runtime.cjs').assertAvatarTarget(page);
      await headerEdit().press('Enter');await avatar().waitFor();
      await avatar().getByRole('button',{name:'CANCEL',exact:true}).click();await avatar().waitFor({state:'detached'});
      await page.locator('.cv-composer-text').focus();await page.mouse.move(500,500);
      await page.screenshot({path:path.join(output,'avatar-chat-pencil.png')});
      // Open from the picture's edge, not just the overlaid pencil.
      await headerEdit().click({position:{x:5,y:16}});await avatar().waitFor();await pick();
      const zoom=avatar().locator('input[type=range]');await zoom.focus();await zoom.press('ArrowRight');await zoom.press('ArrowRight');
      const hit=await avatarHit(avatar());
      const receipt={hit,pencil,keyboardOpened:true};const record=async()=>fs.writeFile(path.join(output,'avatar-modal-hit.json'),JSON.stringify(receipt,null,2));await record();
      await page.screenshot({path:path.join(output,'avatar-modal-open.png')});
      assert.equal(hit.dialog,`avatar-modal-${id}`);assert.equal(hit.modal,true);assert.equal(hit.hittable,true,JSON.stringify(hit));
      let uploads=0,puts=0;
      const track=request=>{const path=new URL(request.url()).pathname;if(request.method()==='POST' && path==='/api/v1/files')uploads++;if(request.method()==='PUT' && path===`/api/v1/agents/${id}`)puts++;};
      page.on('request',track);
      try{
        const saved=await withResponse(page,response=>response.request().method()==='PUT' && new URL(response.url()).pathname===`/api/v1/agents/${id}`,
          ()=>avatar().getByRole('button',{name:'SAVE',exact:true}).click());assert(saved.ok());await avatar().waitFor({state:'detached'});
        await until(()=>headerEdit().evaluate(button=>button===document.activeElement),Boolean,'avatar returns focus to its chat pencil opener');
        assert.equal(uploads,2);assert.equal(puts,1);const canonical=await api('GET',`agents/${id}`);assert(canonical.avatar_path);assert(canonical.avatar_source_path);assert(canonical.avatar_transform);
        assert(canonical.avatar_transform.zoom>1,'keyboard zoom is persisted with the crop');
        receipt.saved={uploads,puts,focusReturned:true,avatar_path:canonical.avatar_path,avatar_source_path:canonical.avatar_source_path,avatar_transform:canonical.avatar_transform};await record();
        await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
        const sidebarRow=()=>page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first();
        await sidebarRow().scrollIntoViewIfNeeded();
        const imageState=await until(()=>sidebarRow().evaluate(button=>{const image=button.querySelector('.ui-shell-avatar-image');return image&&{src:image.src,loaded:image.complete&&image.naturalWidth>0,width:image.naturalWidth,height:image.naturalHeight};}),value=>value?.loaded,'persisted cropped image decodes after a real browser reload');
        assert.equal(imageState.width,512);assert.equal(imageState.height,512);
        const reloaded=await api('GET',`agents/${id}`);
        for(const field of ['avatar_path','avatar_source_path','avatar_transform'])assert.deepEqual(reloaded[field],canonical[field]);
        const imageGet=await page.request.get(imageState.src);assert(imageGet.ok());
        const imageBytes=await imageGet.body();assert.equal(imageBytes.subarray(0,8).toString('hex'),'89504e470d0a1a0a');
        receipt.reloaded={...imageState,status:imageGet.status(),bytes:imageBytes.length,sha256:crypto.createHash('sha256').update(imageBytes).digest('hex')};await record();
        await page.screenshot({path:path.join(output,'avatar-persisted-reloaded.png')});
        const touch=await page.context().browser().newContext({storageState:await page.context().storageState(),viewport:{width:390,height:844},hasTouch:true,isMobile:true});
        try{
          const mobile=await touch.newPage();await mobile.goto(page.url());await mobile.locator('[data-production-ui="opt-in"]').waitFor();
          await mobile.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first().click();
          // #443 hides the idle pencil everywhere; on touch the whole picture is the target.
          const edit=mobile.locator('.ui-shell-header-avatar-edit');
          const target=await edit.evaluate(node=>{const box=element=>{const {x,y,width,height}=element.getBoundingClientRect();return {x,y,width,height};};return {edit:box(node),avatar:box(node.parentElement)};});
          assert.deepEqual(target.edit,target.avatar,'touch target covers the whole picture');
          await edit.tap();await mobile.locator(`#avatar-editor-${id}`).waitFor();
          await mobile.locator(`#avatar-editor-${id}`).getByRole('button',{name:'CANCEL',exact:true}).tap();await mobile.locator(`#avatar-editor-${id}`).waitFor({state:'detached'});
          receipt.touch={opened:true,wholePictureTarget:true};await record();await mobile.screenshot({path:path.join(output,'avatar-chat-pencil-touch.png')});
        }finally{await touch.close();}
        await sidebarRow().click();await headerEdit().focus();await headerEdit().click();await avatar().waitFor();
        await avatar().getByRole('button',{name:'REMOVE',exact:true}).click();await avatar().waitFor({state:'detached'});
        assert.equal(uploads,2);const removed=await api('GET',`agents/${id}`);
        for(const field of ['avatar_path','avatar_source_path','avatar_transform'])assert.equal(removed[field],null);
        await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
        await until(()=>sidebarRow().locator('.ui-shell-avatar-glyph').count(),count=>count===1,'removed photo remains absent after browser reload');
        assert.equal(await sidebarRow().locator('.ui-shell-avatar-image').count(),0);
        const removedReloaded=await api('GET',`agents/${id}`);for(const field of ['avatar_path','avatar_source_path','avatar_transform'])assert.equal(removedReloaded[field],null);
        receipt.removed={uploads,puts,allFieldsNull:true,reloadedGlyph:true};await record();
        await page.screenshot({path:path.join(output,'avatar-removed-reloaded.png')});
        await manage();
        await (await inspect(id)).getByRole('button',{name:'Edit avatar',exact:true}).click();await avatar().waitFor();await pick();
        const delayed=await holdRealResponse(page,'**/api/v1/files',request=>request.method()==='POST');
        try{
          const beforeUploads=uploads,beforePuts=puts;
          await avatar().getByRole('button',{name:'SAVE',exact:true}).click();await until(delayed.captured,Boolean,'actual avatar crop upload held');
          assert(await avatar().getByRole('button',{name:'SAVING…',exact:true}).isDisabled());
          await avatar().getByRole('button',{name:'CANCEL',exact:true}).click();assert(await avatar().isVisible());
          await page.keyboard.press('Escape');assert(await avatar().isVisible());
          await page.mouse.click(2,2);assert(await avatar().isVisible());
          await page.locator(`#avatar-modal-${id}`).getByRole('button',{name:'Close Profile picture',exact:true}).click();assert(await avatar().isVisible());
          await api('POST',`agents/${id}/terminate`);await avatar().waitFor({state:'detached'});await api('POST',`agents/${id}/restore`);
          await until(()=>inspector(id).getByRole('button',{name:'Edit avatar',exact:true}).count(),count=>count===1,'restored target in live graph');
          await inspector(id).getByRole('button',{name:'Edit avatar',exact:true}).click();await avatar().waitFor();await delayed.release();
          await page.waitForTimeout(150);assert.equal(uploads,beforeUploads+1);assert.equal(puts,beforePuts);assert(await avatar().isVisible());
          receipt.stale={uploads:uploads-beforeUploads,puts:puts-beforePuts,reopenedModalVisible:true};await record();
          await avatar().getByRole('button',{name:'CANCEL',exact:true}).click();await avatar().waitFor({state:'detached'});
        }finally{await delayed.release();}
      }finally{page.off('request',track);}
      await close();await settings().waitFor({state:'detached'});
      completed=true;
      }finally{
        if(!completed){await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();}
      }
    });
    await check('embedded management survives category switches and blocks Settings close during a real mutation',async()=>{
      await manage();const id=created[1];assert(id);await checkbox(id).check();
      const delayed=await holdRealResponse(page,'**/api/v1/agents/stop-all',request=>request.method()==='POST');
      try{
        await confirmAction('Stop all agents',['/api/v1/agents/stop-all'],{held:true});
        await until(delayed.captured,Boolean,'real management response held');
        await category('Files');
        await close();const guard=page.locator('#production-settings-close');await guard.waitFor();
        assert(await guard.getByRole('button',{name:'Discard and continue',exact:true}).isDisabled());
        assert((await guard.innerText()).includes('operation is pending'));
        await guard.getByRole('button',{name:'Keep editing',exact:true}).click();
        await category('Manage agents');assert(await checkbox(id).isChecked());
        assert(await management().getByRole('button',{name:'Terminate selected',exact:true}).isDisabled());
        await delayed.release();
        await closeResults();
        assert(await settings().isVisible());assert(await checkbox(id).isChecked());
        await checkbox(id).uncheck();
        await close();await settings().waitFor({state:'detached'});
      }finally{await delayed.release();}
    });
    await check('bulk termination reports each target and restores use retained history with empty-workspace semantics',async()=>{
      await manage();
      const originals=[...created];
      const historyRows=async id=>api('GET',`agents/${id}/history?limit=100&order=asc`);
      const histories=await Promise.all(originals.map(historyRows));
      assert(histories.some(rows=>rows.length>0),'the first-send fixture has retained history');
      for(const id of originals)await checkbox(id).check();
      assert((await management().getByRole('button',{name:'Terminate selected',exact:true}).getAttribute('title')).includes('workspace'));
      await confirmAction('Terminate selected',originals.map(id=>`/api/v1/agents/${id}/terminate`));
      await until(()=>Promise.all(originals.map(id=>api('GET',`agents/${id}`))),rows=>rows.every(row=>row.status==='terminated'),'real bulk termination');
      const outcomes=originals.map(id=>`${id}: Terminated; history retained, workspace removed`);
      const notice=page.locator('[data-toast-id]').filter({hasText:outcomes[0]});
      await notice.waitFor({state:'visible'});
      const message=await notice.locator('span.flex-1').textContent();
      assert.deepEqual(message.split('\n').sort(),[...outcomes].sort(),'the aggregate standard toast contains every exact UUID and workspace outcome once');
      const dismiss=notice.getByRole('button',{name:'Dismiss notification',exact:true});
      assert.equal(await dismiss.count(),1,'the aggregate outcome has one shared dismiss control');
      await dismiss.click();
      await notice.waitFor({state:'detached'});
      assert(await settings().isVisible(),'dismissing the aggregate notice leaves Settings open');
      assert.equal(await legacyPanel().count(),0,'completed termination leaves no permanent management status');
      for(let i=0;i<originals.length;i++)assert.deepEqual(await historyRows(originals[i]),histories[i],'termination retains canonical history');
      await management().getByRole('button',{name:'Refresh agents',exact:true}).click();
      for(const id of originals)await until(()=>listRow(id).innerText(),text=>text.includes('Terminated'),'terminated management row');
      const collision=await api('POST','agents',{title:'UI configured agent'});created.push(collision.id);
      const replacementHistory=await historyRows(collision.id);
      const revived=originals.slice(0,2);
      for(const id of revived)await checkbox(id).check();
      await confirmAction('Restore selected',revived.map(id=>`/api/v1/agents/${id}/restore`));
      await until(resultText,text=>revived.every(id=>text.includes(`${id}: Restored with an empty workspace`)),'each restored identity reports an empty workspace');
      const restored=await Promise.all(revived.map(id=>api('GET',`agents/${id}`)));
      assert(restored.every(agent=>agent.status==='idle'),'both retained identities restore despite the reused title');
      assert.equal(restored[0].title,'UI configured agent (1)');
      assert.equal(new Set([...restored.map(agent=>agent.title),collision.title]).size,3,'restored and replacement names stay distinct');
      for(let i=0;i<revived.length;i++)assert.deepEqual(await historyRows(revived[i]),histories[i],'restoration preserves each identity history');
      const replacement=await api('GET',`agents/${collision.id}`);
      assert.equal(replacement.id,collision.id);assert.equal(replacement.title,collision.title);assert.equal(replacement.status,'idle');
      assert.deepEqual(await historyRows(collision.id),replacementHistory,'replacement history stays separate and unchanged');
      await closeResults();
      await close();await settings().waitFor({state:'detached'});
    });
    await check('Stop-all and Clear-pending require explicit confirmation and show actual counters',async()=>{
      await manage();
      for(const label of ['Stop all agents','Clear all pending inboxes']){
        const endpoint=label==='Stop all agents'?'stop-all':'clear-all';
        const [response]=await confirmAction(label,[`/api/v1/agents/${endpoint}`],{cancelFirst:true});
        const counters=await response.json();
        const expected=endpoint==='stop-all'
          ? `Stopped ${counters.stopped} agents; ${counters.obligations_failed_total} pending callbacks failed`
          : `Cleared ${counters.messages_deleted_total} queued messages from ${counters.agents_cleared} agents; ${counters.outbound_callbacks_failed} outbound, ${counters.awaiting_user_callbacks_failed} user and ${counters.inbound_callbacks_failed} inbound callbacks failed; ${counters.auto_terminated_forks} forks auto-terminated`;
        for(const value of Object.values(counters).filter(value=>typeof value==='number'))assert(Number.isInteger(value)&&value>=0);
        assert(!expected.includes('undefined'),'all displayed counters come from the actual response');
        await until(resultText,text=>text.includes(expected),'the expiring notice renders the actual response counters');
        assert.equal(await legacyPanel().count(),0,'no permanent management status panel');
        await closeResults();
      }
    });
  } finally {
    await check('Management fixture cleanup reconciles canonical targets and workspace outcomes',async()=>{
      const cleanup=await cleanupAgents({request:page.request,baseURL:page.url(),ids:created});
      if(output)await fs.writeFile(path.join(output,'management-cleanup.json'),JSON.stringify(cleanup,null,2));
      assert.deepEqual(cleanup.failures,[],JSON.stringify(cleanup.receipts));
    });
  }
};
