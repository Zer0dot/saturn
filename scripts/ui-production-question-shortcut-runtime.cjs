const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const {withResponse}=require('./ui-observe-response.cjs');

module.exports.runQuestionShortcut=async({page,api,check,until,agent,output,awaitProcessed})=>{
  assert.equal(new URL(page.url()).hostname,'127.0.0.1');
  const trace={requests:[],callbacks:[]};
  const capture=request=>{
    if(request.method()==='POST'&&/\/api\/v1\/agents\/[^/]+\/priority$/.test(new URL(request.url()).pathname)){
      const body=request.postDataJSON();if(body?.callback_id)trace.requests.push({callback_id:body.callback_id,path:new URL(request.url()).pathname});
    }
  };
  page.on('request',capture);
  let target;
  const select=async selected=>{
    await page.locator(`.ui-shell-agent-row[data-agent-id="${selected.id}"]`).first().click();
    await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${selected.id}`,'question shortcut target');
  };
  const send=async text=>{const message=await api('POST',`agents/${target.id}/inbox`,{payload:text});await awaitProcessed(message.id);};
  const count=id=>trace.requests.filter(request=>request.callback_id===id).length;
  const canonicalReply=async callback=>{
    const messages=await until(()=>api('GET',`agents/${target.id}/inbox`),rows=>rows.some(row=>row.callback_id===callback),'canonical callback response is retained in the backend inbox');
    const matches=messages.filter(row=>row.callback_id===callback);assert.equal(matches.length,1,'exactly one canonical response for this callback');return matches[0];
  };
  const key=async(input,extra={})=>input.evaluate((element,extra)=>element.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',code:'Enter',ctrlKey:true,bubbles:true,cancelable:true,...extra})),extra);
  try{
    target=await api('POST','agents',{title:'UI question shortcut target'});await select(target);
    await send('UI lifecycle shortcut questions.');
    const first=page.locator('.cv-request').filter({hasText:'Shortcut color'});
    const second=page.locator('.cv-request').filter({hasText:'Other shortcut answer'});
    await first.waitFor();await second.waitFor();
    const firstId=await first.getAttribute('id'),secondId=await second.getAttribute('id');
    const note=first.getByRole('textbox',{name:'Answer: Shortcut note',exact:true});
    await check('question Ctrl Enter preserves plain Enter and rejects invalid, composing and repeated keys',async()=>{
      await note.focus();await note.press('Control+Enter');assert.equal(count(firstId),0);
      await note.fill('First line');await note.press('Enter');await note.press('x');
      assert.equal(await note.inputValue(),'First line\nx','plain Enter remains multiline');
      await first.getByRole('button',{name:'Amber',exact:true}).click();
      await key(note,{isComposing:true});await key(note,{repeat:true});
      assert.equal(count(firstId),0);assert.equal((await api('GET',`callbacks/${firstId}`)).status,'pending');
      assert.equal((await api('GET',`callbacks/${secondId}`)).status,'pending');
    });
    await check('question Ctrl Enter uses one guarded canonical response and leaves the other form pending',async()=>{
      await first.getByRole('button',{name:'Amber',exact:true}).click();await note.fill('Shortcut note answer');
      await second.getByRole('textbox',{name:'Answer: Other shortcut answer',exact:true}).fill('Other form retained');
      let release;const gate=new Promise(resolve=>{release=resolve;});const active=new Set();let seen=0;
      const pattern=`**/api/v1/agents/${target.id}/priority`;
      const handler=route=>{
        const task=(async()=>{if(route.request().method()==='POST'&&route.request().postDataJSON()?.callback_id===firstId){seen++;await gate;}await route.continue();})();
        active.add(task);task.then(()=>active.delete(task),()=>active.delete(task));return task;
      };
      await page.route(pattern,handler);
      let response;
      try{
        const accepted=withResponse(page,response=>response.request().method()==='POST'&&new URL(response.url()).pathname===`/api/v1/agents/${target.id}/priority`&&response.request().postDataJSON()?.callback_id===firstId,async()=>{
          await note.press('Control+Enter');
          await until(()=>seen,n=>n===1,'real response dispatch held before backend');
          await until(()=>first.getByRole('button',{name:'Submit answer',exact:true}).isDisabled(),Boolean,'pending form locks');
          await key(note,{repeat:true});await key(note);
          assert.equal(count(firstId),1,'pending/repeat cannot dispatch twice');
          assert.equal((await api('GET',`callbacks/${firstId}`)).status,'pending');
          release();
        });
        response=await accepted;
      }finally{
        release();while(active.size)await Promise.all([...active]);await page.unroute(pattern,handler);
      }
      assert(response.ok());const reply=await canonicalReply(firstId);await awaitProcessed(reply.id);
      assert.equal(count(firstId),1);assert.equal((await api('GET',`callbacks/${firstId}`)).status,'fulfilled');
      assert.equal((await api('GET',`callbacks/${secondId}`)).status,'pending');
      assert.equal(await second.getByRole('textbox',{name:'Answer: Other shortcut answer',exact:true}).inputValue(),'Other form retained');
      const rows=await api('GET',`agents/${target.id}/history?limit=100&order=asc`);
      assert.equal(rows.filter(row=>row.message_id===reply.id&&row.msg_type==='callback_response').length,1);
      trace.callbacks.push({id:firstId,response:reply.id,status:'fulfilled',otherPending:secondId});
      assert.equal(await page.locator('.cv-composer-text').inputValue(),'','question shortcut does not send the ordinary composer');
    });
    await check('protected answer Ctrl Enter uses the scoped secure submit path without persisting plaintext',async()=>{
      await send('UI lifecycle shortcut protected.');
      const request=page.locator('.cv-request').filter({hasText:'Protected credential request'});await request.waitFor();
      const id=await request.getAttribute('id');await request.getByRole('button',{name:'Provide securely',exact:true}).click();
      const dialog=page.getByRole('dialog',{name:'Protected credential request',exact:true}),value=dialog.locator('input[type=password]').first();
      await value.press('Control+Enter');assert.equal(count(id),0);
      const synthetic='synthetic-shortcut-credential-not-a-secret';await value.fill(synthetic);
      await key(value,{isComposing:true});await key(value,{repeat:true});assert.equal(count(id),0);
      const response=await withResponse(page,response=>response.request().method()==='POST'&&new URL(response.url()).pathname===`/api/v1/agents/${target.id}/priority`&&response.request().postDataJSON()?.callback_id===id,async()=>{await value.press('Control+Enter');});
      assert(response.ok());const reply=await canonicalReply(id);await awaitProcessed(reply.id);await dialog.waitFor({state:'detached'});
      assert.equal(count(id),1);assert.equal((await api('GET',`callbacks/${id}`)).status,'fulfilled');
      const rows=await api('GET',`agents/${target.id}/history?limit=100&order=asc`);
      assert(!JSON.stringify(rows).includes(synthetic));assert(!(await page.locator('body').innerText()).includes(synthetic));
      assert(!await page.evaluate(value=>JSON.stringify({...localStorage}).includes(value),synthetic));
      trace.callbacks.push({id,response:reply.id,status:'fulfilled',plaintextRetained:false});
    });
  }finally{
    page.off('request',capture);
    const secure=page.getByRole('dialog',{name:'Protected credential request',exact:true});if(await secure.isVisible())await secure.getByRole('button',{name:/^Close /}).click();
    if(target?.id)await api('POST',`agents/${target.id}/terminate`);
    await select(agent);
    fs.writeFileSync(path.join(output,'question-shortcut.json'),JSON.stringify(trace,null,2));
  }
};
