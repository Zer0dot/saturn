const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');

module.exports.runOwnQueue=async({page,context,api,check,until,agent,output,awaitProcessed,assertLayout})=>{
  const origin=new URL(page.url()).origin;
  assert.equal(new URL(origin).hostname,'127.0.0.1','isolated runtime only');
  const trace={checks:[],boundary:'real authenticated REST/SSE, dispatcher and history; no fabricated queue responses'};
  const item=id=>page.locator(`.cv-queue-item[data-queue-id="${id}"]`);
  const queueIds=()=>page.locator('.cv-queue-item').evaluateAll(nodes=>nodes.map(node=>node.dataset.queueId).sort());
  const select=async target=>{
    await page.locator(`.ui-shell-agent-row[data-agent-id="${target.id}"]`).first().click();
    await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${target.id}`,'own queue target selected');
  };
  const original=await api('GET','me'),dispatcher=await api('GET','dispatcher/status');
  const other=await context.browser().newContext();
  let target,second,own=[],foreign,priority;
  const foreignApi=async(method,endpoint,data)=>{
    const response=await other.request.fetch(origin+'/api/v1/'+endpoint,{method,data,headers:{Origin:origin}});
    assert(response.ok(),`${method} ${endpoint}: ${response.status()}`);
    return response.status()===204?null:response.json();
  };
  const snapshots=async label=>{
    trace.checks.push({label,user:await api('GET','me'),queue:await queueIds(),inbox:target?await api('GET',`agents/${target.id}/inbox`):[]});
  };
  const authOriginal=()=>api('POST','login',{display_name:original.display_name,existing:true});
  try{
    await foreignApi('POST','operator/session',{token:process.env.UI_RUNTIME_OPERATOR_TOKEN});
    second=await foreignApi('POST','login',{display_name:'UI own queue second human',existing:true});
    assert.notEqual(second.id,original.id);
    target=await api('POST','agents',{title:'UI own queue identity target'});trace.target=target.id;
    await api('POST','dispatcher/pause',{});
    const payload='UI lifecycle own queue equal text.';
    own=[await api('POST',`agents/${target.id}/inbox`,{payload}),await api('POST',`agents/${target.id}/inbox`,{payload})];
    foreign=await foreignApi('POST',`agents/${target.id}/inbox`,{payload});
    const expected=own.map(row=>row.id).sort();
    await check('personal queue shows only current canonical human IDs and retains equal-text siblings',async()=>{
      assert.equal(new Set([...expected,foreign.id]).size,3);
      for(const row of own){assert.equal(row.sender.kind,'user');assert.equal(row.sender.id,original.id);}
      assert.equal(foreign.sender.id,second.id);
      await select(target);
      await until(queueIds,ids=>JSON.stringify(ids)===JSON.stringify(expected),'only two current-user IDs');
      assert.equal(await item(foreign.id).count(),0);
      const canonical=await api('GET',`agents/${target.id}/inbox`);
      assert.deepEqual(canonical.map(row=>row.id).sort(),[...expected,foreign.id].sort(),'presentation does not mutate the real inbox');
      for(const row of own)await item(row.id).getByRole('button',{name:'Remove',exact:true}).waitFor();
      if(assertLayout)await assertLayout('own-queue-visible');
      await snapshots('own-visible');
    });
    await check('sign-out and authenticated user changes never inherit another human personal queue',async()=>{
      try{
        await page.getByRole('button',{name:'Open Settings',exact:true}).click();
        const settings=page.locator('#settings-lane-dialog'),category=settings.locator('#settings-category');
        if(await category.isVisible())await category.selectOption({label:'Account'});
        else await settings.getByRole('button',{name:'Account',exact:true}).click();
        await settings.getByRole('button',{name:'Sign out',exact:true}).click();
        await page.locator('[data-production-ui="opt-in"]').waitFor({state:'detached'});
        assert.deepEqual(await queueIds(),[],'signed-out document has no personal rows');
        await api('POST','login',{display_name:second.display_name,existing:true});
        await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await select(target);
        await until(queueIds,ids=>ids.length===1&&ids[0]===foreign.id,'second human sees only their canonical send');
        for(const row of own)assert.equal(await item(row.id).count(),0);
        await snapshots('second-human-visible');
      }finally{
        await authOriginal();await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await select(target);
        await until(queueIds,ids=>JSON.stringify(ids)===JSON.stringify(expected),'original identity restored without second-human rows');
      }
    });
    await check('normal and priority sends reconcile to canonical history by ID without queue duplication',async()=>{
      priority=await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle own queue priority.'});
      assert.equal(await item(priority.id).count(),0,'priority is not a queued-tail row');
      await page.evaluate(()=>{
        window.__ownQueueDuplicates=[];
        window.__ownQueueObserver?.disconnect();
        window.__ownQueueObserver=new MutationObserver(()=>{
          const queued=[...document.querySelectorAll('.cv-queue-item')].map(node=>node.dataset.queueId);
          const history=[...document.querySelectorAll('.cv-transcript .cv-human[data-message-id]')].map(node=>node.dataset.messageId);
          for(const id of queued.filter(id=>history.includes(id)))if(!window.__ownQueueDuplicates.includes(id))window.__ownQueueDuplicates.push(id);
        });
        window.__ownQueueObserver.observe(document.body,{childList:true,subtree:true});
      });
      await api('POST','dispatcher/resume',{});
      const all=[...own,foreign,priority];
      const history=await until(()=>api('GET',`agents/${target.id}/history?limit=100&order=asc`),rows=>all.every(message=>rows.some(row=>row.message_id===message.id)),'all real send IDs persisted once');
      for(const row of all){
        assert.equal(history.filter(entry=>entry.message_id===row.id).length,1);
        await until(()=>page.locator(`.cv-transcript .cv-human[data-message-id="${row.id}"]`).count(),n=>n===1,'canonical history row '+row.id);
        assert.equal(await item(row.id).count(),0);
      }
      await awaitProcessed(own[0].id);
      assert.deepEqual(await page.evaluate(()=>window.__ownQueueDuplicates),[]);
      trace.history=history;
      await snapshots('all-processed');
    });
    await check('personal Remove deletes only its canonical own ID and leaves hidden other-human sends intact',async()=>{
      await api('POST','dispatcher/pause',{});
      const ownLast=await api('POST',`agents/${target.id}/inbox`,{payload});
      const otherLast=await foreignApi('POST',`agents/${target.id}/inbox`,{payload});
      await item(ownLast.id).getByRole('button',{name:'Remove',exact:true}).click();
      await until(()=>api('GET',`agents/${target.id}/inbox`),rows=>!rows.some(row=>row.id===ownLast.id),'own Remove reached real backend');
      const left=await api('GET',`agents/${target.id}/inbox`);
      assert(left.some(row=>row.id===otherLast.id&&row.sender.id===second.id));
      assert.equal(await item(otherLast.id).count(),0);
      trace.removed=ownLast.id;trace.hiddenSurvivor=otherLast.id;
    });
  }finally{
    await other.close();
    try{
      await authOriginal();
      if(target?.id)await api('POST',`agents/${target.id}/terminate`);
      await api('POST',dispatcher.paused?'dispatcher/pause':'dispatcher/resume',{});
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await select(agent);
    }finally{
      await page.evaluate(()=>window.__ownQueueObserver?.disconnect()).catch(()=>{});
      fs.writeFileSync(path.join(output,'own-queue-lifecycle.json'),JSON.stringify(trace,null,2));
    }
  }
};
