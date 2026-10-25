const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const {withResponse} = require('./ui-observe-response.cjs');

module.exports.runConversationParity = async ({page, context, api, check, until, output, agent, uploads, sendAndProcess, rows, awaitProcessed}) => {
  const select = async () => {
    await page.locator('.ui-shell-agent-row').filter({hasText:agent.title}).first().click();
    await until(() => page.locator('.ui-shell-header').innerText(), text => text.includes(agent.title), 'original conversation selected');
  };
  await select();
  await check('Settings Files search previews, downloads and guards actual origin navigation', async () => {
    const settings=()=>page.locator('#settings-lane-dialog');
    const category=async name=>{const select=settings().locator('#settings-category');if(await select.isVisible())await select.selectOption({label:name});else await settings().getByRole('button',{name,exact:true}).click();await settings().getByRole('heading',{name,exact:true}).waitFor();};
    const uploaded=uploads.find(upload=>upload.mime_type==='image/png' && upload.path);assert(uploaded);
    const original=await api('GET','me');
    let downloaded,other;
    const popup=async request=>{if(request.isNavigationRequest() && new URL(request.url()).pathname==='/api/v1/files/'+uploaded.path.split('/').pop())downloaded=request.url();};
    context.on('request',popup);
    try{
      other=await api('POST','agents',{title:'UI Files navigation guard target'});assert(other.id);
      await page.locator(`.ui-shell-agent-row[data-agent-id="${other.id}"]`).click();
      await until(()=>page.locator('.ui-shell-header').innerText(),text=>text.includes(other.title),'independent conversation selected before Files navigation');
      assert.equal(await page.locator('.ui-shell-sidebar').getByRole('button',{name:'Files',exact:true}).count(),0);
      assert.equal(await page.locator('.ui-shell-sidebar').getByRole('button',{name:'Manage agents',exact:true}).count(),0);
      await page.getByRole('button',{name:'Open Settings',exact:true}).click();
      const search=settings().getByRole('searchbox',{name:'Search settings controls'});
      await search.fill('download');
      await settings().getByRole('button',{name:'Conversation files Files',exact:true}).click();
      const file=settings().locator('.production-file-row').filter({hasText:uploaded.path.split('/').pop()}).first();
      await file.getByRole('button',{name:'Preview',exact:true}).click();
      const preview=page.locator('#production-file-preview');await preview.waitFor();
      assert(await preview.evaluate(dialog=>dialog.matches(':modal')));assert(await settings().isVisible());
      await preview.getByRole('button',{name:/^Close /}).click();
      await until(()=>file.getByRole('button',{name:'Preview',exact:true}).evaluate(button=>button===document.activeElement),Boolean,'preview focus restored to embedded Files');
      await file.getByRole('button',{name:'Download',exact:true}).click();
      await until(()=>downloaded,Boolean,'download uses canonical file route');
      await category('Account');await page.locator('#production-display-name').fill('Unapplied Files navigation guard');
      await category('Files');
      const before=page.url();
      await file.getByRole('button',{name:'Go to message',exact:true}).click();
      const guard=page.locator('#production-settings-close');await guard.waitFor();
      assert.equal(page.url(),before);assert(await settings().isVisible());
      assert((await page.locator('.ui-shell-header').innerText()).includes(other.title));
      await guard.getByRole('button',{name:'Keep editing',exact:true}).click();
      await category('Account');assert.equal(await page.locator('#production-display-name').inputValue(),'Unapplied Files navigation guard');
      await category('Files');await file.getByRole('button',{name:'Go to message',exact:true}).click();
      await guard.getByRole('button',{name:'Discard and continue',exact:true}).click();
      await settings().waitFor({state:'detached'});
      await until(()=>page.evaluate(name=>{const entry=document.activeElement?.closest('[data-entry-id]');return !!entry && [...entry.querySelectorAll('.cv-attachment img')].some(image=>image.alt===name);},uploaded.path.split('/').pop()),Boolean,'actual file origin focused after admitted Settings teardown');
      assert((await page.locator('.ui-shell-header').innerText()).includes(agent.title));
      assert.equal((await api('GET','me')).display_name,original.display_name);
    }finally{
      context.off('request',popup);
      if(other?.id)await api('POST',`agents/${other.id}/terminate`);
      for(const popup of context.pages())if(popup!==page)await popup.close();
      for(const id of ['production-file-preview','production-settings-close','settings-lane-dialog']){
        const dialog=page.locator('#'+id);if(await dialog.isVisible()){
          if(id==='production-settings-close')await dialog.getByRole('button',{name:'Keep editing',exact:true}).click();
          else await dialog.getByRole('button',{name:/^Close /}).click();
        }
      }
    }
  });
  await check('owned canonical row copied by Fork From rewinds only the copy', async () => {
    const original = await rows();
    const source = original.find(row=>row.msg_type==='standard' && row.role.toLowerCase()==='user' &&
      JSON.stringify(row.content).includes('UI lifecycle manually edited after rewind.'));
    assert(source?.message_id);
    const sourceQueue=await api('GET',`agents/${agent.id}/inbox`);
    const sourceState=await api('GET',`agents/${agent.id}`);
    const copy=await api('POST',`agents/${agent.id}/duplicate`,{title:'Copied Edit proof',up_to_seq:original.at(-1).seq});
    const draft=await page.locator('.cv-composer-text').inputValue();
    try {
      await page.locator('.ui-shell-agent-row').filter({hasText:copy.title}).first().click();
      await page.locator(`.ui-conversation[data-conversation-id="production-history-${copy.id}"]`).waitFor();
      const row=page.locator(`.cv-human[data-message-id="${source.message_id}"]`);
      await row.waitFor(); await row.hover(); const payload=await row.locator('.cv-prose').innerText();
      await row.getByRole('button',{name:'Edit',exact:true}).click();
      const response = await withResponse(page, response=>response.request().method()==='POST' &&
        new URL(response.url()).pathname===`/api/v1/agents/${copy.id}/history/${source.message_id}/rewind`, async () => {
        await page.getByRole('dialog',{name:'Rewind to edit this message',exact:true})
        .getByRole('button',{name:'Rewind and edit',exact:true}).click();
      });
      assert(response.ok());
      await until(()=>page.locator('.cv-composer-text').inputValue(),text=>text.trim()===payload.trim(),'copy message prefills without rerun');
      assert.deepEqual(await rows(),original,'source history unchanged');
      assert.deepEqual(await api('GET',`agents/${agent.id}/inbox`),sourceQueue,'source queue unchanged');
      assert.equal((await api('GET',`agents/${agent.id}`)).status,sourceState.status,'source run state unchanged');
      const copyHistory=await api('GET',`agents/${copy.id}/history?limit=100&order=asc`);
      assert(!copyHistory.some(row=>row.message_id===source.message_id),'only copied anchor and its copied tail removed');
    } finally {await select();await page.locator('.cv-composer-text').fill(draft);}
  });
  await check('actual sandbox tool stdout stderr exit status and sanitized Copy are inspectable', async () => {
    await sendAndProcess('UI lifecycle tool inspection.');
    const details = page.locator('.cv-activity').filter({hasText:'ordinary synthetic tool stdout'}).last();
    await details.locator(':scope > summary').click();
    for (const nested of await details.locator('details').all()) {
      if (await nested.getAttribute('open') === null) await nested.locator(':scope > summary').click();
    }
    assert.match(await details.innerText(), /ordinary synthetic tool stdout/);
    assert.match(await details.innerText(), /synthetic tool warning/);
    assert.match(await details.innerText(), /exit_code[\s\S]*3/);
    assert(!(await details.innerText()).includes('synthetic-hidden-value'));
    await context.grantPermissions(['clipboard-read','clipboard-write']);
    const result = details.locator('.cv-activity-detail').filter({hasText:'ordinary synthetic tool stdout'}).last();
    await result.getByRole('button',{name:'Copy code',exact:true}).click();
    await until(() => result.innerText(), text => text.includes('Copied'), 'actual clipboard promise success');
    const copied = await page.evaluate(() => navigator.clipboard.readText());
    assert(copied.includes('ordinary synthetic tool stdout'));
    assert(!copied.includes('synthetic-hidden-value'));
    await page.screenshot({path:path.join(output,'tool-detail-sanitized-copy.png')});
  });
  await check('batched ordinary callback survives reload and failed transport retry without duplicate fulfillment', async () => {
    await sendAndProcess('UI lifecycle ordinary callback.');
    const request = page.locator('.cv-request').filter({hasText:'Choose a color'});
    await request.waitFor();
    const callback = await request.getAttribute('id');
    await page.reload(); await page.locator('[data-production-ui="opt-in"]').waitFor(); await select();
    await request.waitFor();
    const other = await context.browser().newContext();
    try {
      const origin = new URL(page.url()).origin;
      const call = (endpoint, data) => other.request.post(origin + '/api/v1/' + endpoint, {data, headers:{Origin:origin}});
      assert((await call('operator/session',{token:process.env.UI_RUNTIME_OPERATOR_TOKEN})).ok());
      assert((await call('login',{display_name:'UI callback unauthorized tester',existing:true})).ok());
      const forbidden = await call(`agents/${agent.id}/priority`,{payload:'synthetic unauthorized answer',callback_id:callback});
      assert.equal(forbidden.status(),403);
      assert.equal((await api('GET',`callbacks/${callback}`)).status,'pending');
    } finally { await other.close(); }
    await request.getByRole('button',{name:'Amber',exact:true}).click();
    await request.getByRole('textbox',{name:'Answer: Add a note',exact:true}).fill('UI lifecycle batched answer.');
    await page.route(`**/api/v1/agents/${agent.id}/priority`, route => route.abort('failed'));
    try {
      await request.getByRole('button',{name:'Submit answer',exact:true}).click();
      await until(() => request.innerText(), text => /could not|not confirmed|try again/i.test(text), 'actual answer transport error');
      assert.equal(await request.getByRole('textbox',{name:'Answer: Add a note',exact:true}).inputValue(),'UI lifecycle batched answer.');
    } finally { await page.unroute(`**/api/v1/agents/${agent.id}/priority`); }
    const accepted = await withResponse(page, response => response.request().method()==='POST' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/priority`, async () => {
      await request.getByRole('button',{name:'Submit answer',exact:true}).click();
    });
    const response = await accepted; assert(response.ok());
    const message = await response.json(); await awaitProcessed(message.id);
    assert.equal((await api('GET',`callbacks/${callback}`)).status,'fulfilled');
    await request.waitFor({state:'detached'});
    const canonical = (await rows()).filter(row=>row.message_id===message.id);
    assert.equal(canonical.length,1); assert.equal(canonical[0].msg_type,'callback_response');
    assert.equal(await page.locator(`.cv-human[data-message-id="${message.id}"]`).getByRole('button',{name:'Edit',exact:true}).count(),0);
  });
  await check('protected callback uses scoped form and persists no synthetic plaintext in history or storage', async () => {
    await sendAndProcess('UI lifecycle protected callback.');
    const request = page.locator('.cv-request').filter({hasText:'Protected credential request'});
    await request.waitFor();
    assert.equal(await request.locator('textarea,input').count(),0);
    const callback = await request.getAttribute('id');
    await request.getByRole('button',{name:'Provide securely',exact:true}).click();
    const dialog = page.getByRole('dialog',{name:'Protected credential request',exact:true});
    const synthetic = 'synthetic-ui-credential-not-a-secret';
    await dialog.locator('input[type=password]').fill(synthetic);
    await dialog.getByRole('button',{name:/^Close /}).click();
    await request.getByRole('button',{name:'Provide securely',exact:true}).click();
    assert.equal(await dialog.locator('input[type=password]').inputValue(),'');
    await dialog.locator('input[type=password]').fill(synthetic);
    const accepted = await withResponse(page, response => response.request().method()==='POST' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/priority`, async () => {
      await dialog.getByRole('button',{name:'Submit securely',exact:true}).click();
    });
    const response = await accepted; assert(response.ok()); const reply = await response.json();
    await awaitProcessed(reply.id);
    await dialog.waitFor({state:'detached'});
    assert.equal((await api('GET',`callbacks/${callback}`)).status,'fulfilled');
    assert(!JSON.stringify(await rows()).includes(synthetic));
    assert(!(await page.locator('body').innerText()).includes(synthetic));
    assert(!await page.evaluate(value => JSON.stringify({...localStorage}).includes(value),synthetic));
    const protectedRow = (await rows()).find(row => row.message_id === reply.id);
    assert(protectedRow); assert.equal(protectedRow.msg_type,'callback_response');
    const human = page.locator(`.cv-human[data-message-id="${reply.id}"]`);
    await human.waitFor(); assert.equal(await human.getByRole('button',{name:'Edit',exact:true}).count(),0);
  });
  await check('read-only Ask answers are chronological and Continue creates a persistent copy without sending', async () => {
    const before = (await rows()).map(row=>row.message_id || row.seq);
    await page.getByRole('button',{name:'Ask',exact:true}).click();
    const ask = page.getByRole('dialog',{name:'Ask '+agent.title,exact:true});
    await ask.getByRole('textbox',{name:'Question',exact:true}).fill('UI lifecycle snapshot question.');
    const requested = await withResponse(page, response => response.request().method()==='POST' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/ask`, async () => {
      await ask.getByRole('button',{name:'Ask',exact:true}).click();
    });
    const response = await requested; assert.equal(response.status(),202);
    const ids = await response.json(); assert(ids.fork_id && ids.callback_id);
    await until(() => api('GET',`callbacks/${ids.callback_id}`), row=>row.status==='fulfilled','actual ephemeral snapshot answer');
    const block = page.locator('.cv-activity').filter({hasText:'UI lifecycle snapshot question.'}).last();
    await block.locator(':scope > summary').click();
    for (const nested of await block.locator('details').all()) {
      if (await nested.getAttribute('open') === null) await nested.locator(':scope > summary').click();
    }
    const continueButton = block.getByRole('button',{name:'Continue conversation',exact:true});
    await continueButton.waitFor();
    const mark = await api('GET','agents');
    await continueButton.click();
    const dialog = page.getByRole('dialog',{name:'Continue snapshot conversation',exact:true});
    const continued = await withResponse(page, response => response.request().method()==='POST' && new URL(response.url()).pathname===`/api/v1/agents/${ids.fork_id}/continue`, async () => {
      await dialog.getByRole('button',{name:'Continue conversation',exact:true}).click();
    });
    const copied = await continued.json(); assert(copied.id && copied.id!==agent.id);
    await until(() => page.locator('.ui-shell-header').innerText(), text=>text.includes(copied.title),'continued agent selected');
    const copiedRows = await api('GET',`agents/${copied.id}/history?limit=100&order=asc`);
    assert(copiedRows.some(row=>JSON.stringify(row.content).includes('UI lifecycle snapshot question.')));
    assert.equal((await api('GET',`agents/${copied.id}/inbox`)).length,0);
    assert.deepEqual((await rows()).map(row=>row.message_id || row.seq),before);
    assert((await api('GET','agents')).length >= mark.length);
    await select();
  });
  await check('failed read-only Ask preserves failure and Continue copies without mutating the source or sending', async () => {
    await select();
    const before = (await rows()).map(row=>row.message_id || row.seq);
    await api('POST','dispatcher/pause',{});
    try {
      await page.getByRole('button',{name:'Ask',exact:true}).click();
      const dialog = page.getByRole('dialog',{name:'Ask '+agent.title,exact:true});
      await dialog.getByRole('textbox',{name:'Question',exact:true}).fill('UI lifecycle failed snapshot question.');
      const requested = await withResponse(page, response => response.request().method()==='POST' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/ask`, async () => {
        await dialog.getByRole('button',{name:'Ask',exact:true}).click();
      });
      const ids = await requested.json(); assert(ids.callback_id && ids.fork_id);
      await api('POST',`agents/${ids.fork_id}/stop`,{});
      await until(() => api('GET',`callbacks/${ids.callback_id}`), row=>row.status==='failed','actual stopped snapshot fails its callback');
      const failure = page.locator(`.cv-ask-body[data-callback-id="${ids.callback_id}"]`);
      await failure.waitFor({state:'attached'});
      const block = page.locator('.cv-activity').filter({has:failure});
      if (await block.getAttribute('open') === null) await block.locator(':scope > summary').click();
      for (const nested of await block.locator('details').all()) {
        if (await nested.getAttribute('open') === null) await nested.locator(':scope > summary').click();
      }
      const continuation = failure.getByRole('button',{name:'Continue conversation',exact:true});
      await continuation.waitFor();
      assert.match(await failure.innerText(), /Ask failed/);
      assert(!/answered/.test(await failure.innerText()),'a failure is never relabeled as an answer');
      await continuation.click();
      const confirm = page.getByRole('dialog',{name:'Continue snapshot conversation',exact:true});
      const continued = await withResponse(page, response => response.request().method()==='POST' && new URL(response.url()).pathname===`/api/v1/agents/${ids.fork_id}/continue`, async () => {
        await confirm.getByRole('button',{name:'Continue conversation',exact:true}).click();
      });
      const copied = await continued.json(); assert(copied.id && copied.id!==agent.id);
      assert.equal((await api('GET',`agents/${copied.id}/inbox`)).length,0,'Continue never sends');
      assert.deepEqual((await rows()).map(row=>row.message_id || row.seq),before,'source history untouched');
      assert.equal((await api('GET',`callbacks/${ids.callback_id}`)).status,'failed','failure record remains failed');
    } finally { await api('POST','dispatcher/resume',{}); await select(); }
  });
  await check('single queued agent and callback Delete uses canonical ID, cancel and failure retry without clearing siblings', async () => {
    await select();
    const marker = `UI lifecycle queued pair:${agent.id}.`;
    const sender = await api('POST','agents',{title:'Queue sender proof'});
    const sent = await api('POST',`agents/${sender.id}/priority`,{payload:marker});
    await until(()=>api('GET',`agents/${sender.id}/history?limit=10&order=asc`), rows=>rows.some(row=>JSON.stringify(row.content).includes(marker)),'real sender is executing before dispatch pause');
    await api('POST','dispatcher/pause',{});
    let callback, standard;
    try {
      const inbox = await until(() => api('GET',`agents/${agent.id}/inbox`), entries => entries.some(row=>row.payload==='UI lifecycle per-item callback queued.') && entries.some(row=>row.payload==='UI lifecycle per-item standard queued.'), 'real executing agent sends both queued items');
      standard = inbox.find(row=>row.payload==='UI lifecycle per-item standard queued.');
      callback = inbox.find(row=>row.payload==='UI lifecycle per-item callback queued.');
      assert.equal(standard.sender.kind,'agent'); assert.equal(standard.sender.id,sender.id); assert.equal(callback.msg_type,'callback_request');
      fs.writeFileSync(path.join(output,'queue-tool-proof.json'),JSON.stringify({sender:sender.id,history:await api('GET',`agents/${sender.id}/history?limit=40&order=asc`),queued:[standard,callback]},null,2));
      const survivor = await api('POST',`agents/${agent.id}/inbox`,{payload:'UI lifecycle per-item survivor.'});
      const item = id => page.locator(`.cv-queue-item[data-queue-id="${id}"]`);
      await item(standard.id).getByRole('button',{name:'Delete',exact:true}).click();
      let confirm = page.getByRole('dialog',{name:'Delete queued message',exact:true});
      await confirm.getByRole('button',{name:'Cancel',exact:true}).click();
      assert((await api('GET',`agents/${agent.id}/inbox`)).some(row=>row.id===standard.id),'Cancel leaves exact row');
      await item(standard.id).getByRole('button',{name:'Delete',exact:true}).click();
      const removed = await withResponse(page, response=>response.request().method()==='DELETE' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/inbox/${standard.id}`, async () => {
        await confirm.getByRole('button',{name:'Delete message',exact:true}).click();
      });
      assert(removed.ok());
      await item(standard.id).waitFor({state:'detached'});
      const url = `**/api/v1/agents/${agent.id}/inbox/${callback.id}`;
      await page.route(url,route=>route.abort('failed'));
      try {
        await item(callback.id).getByRole('button',{name:'Delete',exact:true}).click();
        await confirm.waitFor();
        assert.match(await confirm.innerText(),/callback will fail.*asker will be notified/is);
        await confirm.getByRole('button',{name:'Delete message',exact:true}).click();
        await page.getByRole('alert').filter({hasText:'Could not remove queued message'}).waitFor();
        assert.equal((await api('GET',`callbacks/${callback.callback_id}`)).status,'pending','failed transport has no cascade');
      } finally { await page.unroute(url); }
      await item(callback.id).getByRole('button',{name:'Delete',exact:true}).click();
      const deleted = await withResponse(page, response=>response.request().method()==='DELETE' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/inbox/${callback.id}`, async () => {
        await confirm.getByRole('button',{name:'Delete message',exact:true}).click();
      });
      assert(deleted.ok());
      await item(callback.id).waitFor({state:'detached'});
      assert.equal((await api('GET',`callbacks/${callback.callback_id}`)).status,'failed');
      const remaining = await api('GET',`agents/${agent.id}/inbox`);
      assert(remaining.some(row=>row.id===survivor.id),'single Delete retains independent sibling');
      assert((await api('GET',`agents/${sender.id}/inbox`)).some(row=>row.callback_id===callback.callback_id && row.msg_type==='callback_failed'),'real cascade notifies the actual asker');
    } catch (error) {
      const state = {sender:await api('GET',`agents/${sender.id}`),
        history:await api('GET',`agents/${sender.id}/history?limit=40&order=asc`),
        inbox:await api('GET',`agents/${agent.id}/inbox`),
        dispatcher:await api('GET','dispatcher/status')};
      fs.writeFileSync(path.join(output,'queue-tool-failure.json'),JSON.stringify(state,null,2));
      throw error;
    } finally {
      await api('POST','dispatcher/resume',{});
      await awaitProcessed(sent.id);
      // Only synthetic rows from this case; let the actual dispatcher drain.
    }
  });

  await check('two human accounts retain personal Remove versus explicit management Delete with exact-ID sibling isolation', async () => {
    await select();
    const other = await context.browser().newContext();
    const endpoint = path => new URL('/api/v1/'+path,page.url()).href;
    const origin = new URL(page.url()).origin;
    await api('POST','dispatcher/pause',{});
    try {
      const operator = await other.request.post(endpoint('operator/session'),{data:{token:process.env.UI_RUNTIME_OPERATOR_TOKEN},headers:{Origin:origin}});
      assert(operator.ok(),'second human independently satisfies existing operator authority');
      const login = await other.request.post(endpoint('login'),{data:{display_name:'UI queue second human',existing:true},headers:{Origin:origin}});
      assert(login.ok()); const second = await login.json(); assert(second.id);
      const text = 'UI lifecycle two-human identical queue payload.';
      const own = await api('POST',`agents/${agent.id}/inbox`,{payload:text});
      const submitted = await other.request.post(endpoint(`agents/${agent.id}/inbox`),{data:{payload:text},headers:{Origin:origin}});
      assert(submitted.ok()); const external = await submitted.json(); assert.notEqual(own.id,external.id);
      assert.equal(external.sender.id,second.id);
      const item = id => page.locator(`.cv-queue-item[data-queue-id="${id}"]`);
      await item(own.id).getByRole('button',{name:'Remove',exact:true}).waitFor();
      const foreign = item(external.id);
      await foreign.getByRole('button',{name:'Delete',exact:true}).waitFor();
      assert.equal(await foreign.getByRole('button',{name:'Remove',exact:true}).count(),0);
      assert.equal(await foreign.getByRole('button',{name:'Edit',exact:true}).count(),0);
      await foreign.getByRole('button',{name:'Delete',exact:true}).click();
      const confirm = page.getByRole('dialog',{name:'Delete queued message',exact:true});
      assert.match(await confirm.innerText(),/another person/i);
      await confirm.getByRole('button',{name:'Cancel',exact:true}).click();
      assert((await api('GET',`agents/${agent.id}/inbox`)).some(row=>row.id===external.id));
      await foreign.getByRole('button',{name:'Delete',exact:true}).click();
      const removed = await withResponse(page, response=>response.request().method()==='DELETE' && new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/inbox/${external.id}`, async () => {
        await confirm.getByRole('button',{name:'Delete message',exact:true}).click();
      });
      assert(removed.ok()); await foreign.waitFor({state:'detached'});
      const after = await api('GET',`agents/${agent.id}/inbox`);
      assert(after.some(row=>row.id===own.id && row.payload===text),'canonical own sibling survives identical-payload foreign Delete');
      await item(own.id).getByRole('button',{name:'Remove',exact:true}).click();
      await item(own.id).waitFor({state:'detached'});
    } finally { await other.close(); await api('POST','dispatcher/resume',{}); }
  });

};
