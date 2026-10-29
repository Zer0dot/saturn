const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const crypto=require('node:crypto');
const {withResponse}=require('./ui-observe-response.cjs');
const {holdRealResponse}=require('./ui-held-response.cjs');

async function runRestoration({page,context,api,check,until,agent,rows,awaitProcessed,output}) {
  const input=page.locator('#production-composer-text');
  const transcript=()=>page.locator('.cv-transcript');
  const trace={kind:'actual isolated backend, dispatcher, REST, SSE and persisted history; provider only scripted',requests:[],poses:[]};
  const requestListener=request=>{const url=new URL(request.url());if(url.pathname.startsWith('/api/v1/'))trace.requests.push({method:request.method(),path:url.pathname,query:url.search,body:request.postData()});};
  page.on('request',requestListener);
  const select=async owner=>{await page.locator('.ui-shell-agent-row').filter({hasText:owner.title}).first().click();await until(()=>transcript().getAttribute('id'),id=>id===`production-history-${owner.id}`,'canonical conversation selected');};
  const expand=async()=>{for(const detail of await transcript().locator('details').all())if(await detail.getAttribute('open')===null)await detail.locator(':scope > summary').click();};
  try {
    await select(agent);
    await check('restored slash shelf filters real attached skills and keyboard choices only insert drafts',async()=>{
      await api('POST','skills',{name:'ui-restoration-notes',description:'Synthetic restoration notes skill',body:'# Synthetic notes',when_to_use:'UI restoration verification'});
      await api('POST',`agents/${agent.id}/skills/ui-restoration-notes`);
      await input.fill('/');
      const menu=page.getByRole('listbox',{name:'Commands',exact:true});await menu.waitFor();
      await until(()=>menu.getByRole('option').allTextContents(),texts=>texts.some(text=>text.includes('/ui-restoration-notes')),'actual attached skill projected without opening Loadout');
      const before=trace.requests.length;
      const portHeight=await transcript().evaluate(node=>node.clientHeight);
      await input.fill('/ui-restoration');await input.press('Tab');
      assert.equal(await input.inputValue(),'/ui-restoration-notes ');
      assert.equal(await menu.count(),0);
      assert.equal(await transcript().evaluate(node=>node.clientHeight),portHeight,'floating menu reserves no transcript height');
      assert(!trace.requests.slice(before).some(request=>request.method==='POST'),'selecting a skill never runs or sends it');
      await input.fill('/no-such-restoration-command');assert.match(await menu.innerText(),/No matching commands/);
      await input.press('Escape');assert.equal(await menu.count(),0);assert.equal(await transcript().getAttribute('id'),`production-history-${agent.id}`);
      await input.fill('/');await input.press('ArrowDown');
      assert.match(await menu.locator('[aria-selected="true"]').innerText(),/ui-restoration-notes/);
      await input.press('ArrowUp');await input.press('Enter');
      assert.equal(await input.inputValue(),'/ask ');
      assert(!trace.requests.slice(before).some(request=>request.method==='POST'),'Ask choice primes rather than submits');
      assert(await page.locator('.cv-priority input').isDisabled(),'Ask never offers priority interruption');
    });
    await check('inline snapshot Ask keeps noninterrupting request routing, full answer, record reopening and per-agent drafts',async()=>{
      const question='UI lifecycle restoration inline snapshot.';
      const before=(await rows()).map(row=>row.message_id||row.seq);
      await input.fill('/ask '+question);
      const mark=trace.requests.length;
      const response=await withResponse(page,response=>response.request().method()==='POST'&&new URL(response.url()).pathname===`/api/v1/agents/${agent.id}/ask`,()=>page.getByRole('button',{name:'Ask',exact:true}).click());
      assert.equal(response.status(),202);const ids=await response.json();trace.inline=ids;
      const card=page.locator(`.cv-inline-ask[data-callback-id="${ids.callback_id}"]`);await card.waitFor();
      assert.equal(await card.locator('.cv-ask-question').textContent(),question);
      const canonical=await until(()=>api('GET',`callbacks/${ids.callback_id}`),callback=>callback.status==='fulfilled','actual snapshot completes');
      const comparison={callback_id:ids.callback_id,expected_owner:agent.id,
        card_scope:`.cv-inline-ask[data-callback-id="${ids.callback_id}"] .cv-ask-answer`,
        observed_card_identity:'UNAVAILABLE: no additional attribute read',
        observed_selected_owner:'UNAVAILABLE: no additional owner read',
        last_card:{state:'NOT_READ'}};
      const retain=(key,value,present=true,readError,readFailed=false)=>{
        try {
          const type=value===null?'null':Array.isArray(value)?'array':typeof value;
          const snapshot={at:Date.now(),present,type};
          if(readFailed){snapshot.state='READ_FAILED';snapshot.error_name=typeof readError?.name==='string'?readError.name.slice(0,80):'UNAVAILABLE';}
          else if(!present)snapshot.state='MISSING';
          else if(value===undefined)snapshot.state='UNDEFINED';
          else {
            snapshot.state=value===null?'NULL':typeof value!=='string'?'NONSTRING':value===''?'EMPTY':'STRING';
            snapshot.string_length=typeof value==='string'?value.length:null;
            snapshot.string_bytes=typeof value==='string'?Buffer.byteLength(value,'utf8'):null;
            const encoded=JSON.stringify(value);
            snapshot.escaped_value=encoded.slice(0,2048);
            snapshot.encoded_length=encoded.length;
            snapshot.truncated=encoded.length>2048;
            snapshot.sha256=crypto.createHash('sha256').update(encoded,'utf8').digest('hex');
            snapshot.hash_encoding='JSON.stringify(raw typed value), UTF-8';
          }
          comparison[key]=snapshot;
          trace.inlineAnswerComparison=comparison;
        } catch {
          try {comparison[key]={at:Date.now(),present,type:typeof value,state:'DIAGNOSTIC_SERIALIZATION_FAILED'};trace.inlineAnswerComparison=comparison;} catch {}
        }
      };
      retain('canonical',canonical.response_payload,Object.hasOwn(canonical,'response_payload'));
      retain('canonical_callback_id',canonical.id,Object.hasOwn(canonical,'id'));
      comparison.canonical_status=canonical.status;
      await until(async()=>{
        try {
          const text=await card.locator('.cv-ask-answer').textContent();
          retain('last_card',text);
          return text;
        } catch(error){retain('last_card',undefined,false,error,true);throw error;}
      },text=>text===canonical.response_payload,'full canonical answer in docked card');
      assert.equal(await input.inputValue(),'');
      assert(!trace.requests.slice(mark).some(request=>request.method==='POST'&&/\/(priority|inbox)$/.test(request.path)),'Ask never falls through to ordinary send');
      assert.deepEqual((await rows()).map(row=>row.message_id||row.seq),before,'snapshot leaves target context unchanged');
      await card.getByRole('button',{name:'Close Ask card',exact:true}).click();
      await expand();
      const record=transcript().locator('.cv-ask-body').filter({has:page.locator('.cv-ask-question',{hasText:question})});
      await record.getByRole('button',{name:'View Ask',exact:true}).click();await card.waitFor();
      assert.equal(await card.locator('.cv-ask-answer').textContent(),canonical.response_payload);
      await input.fill('unsent restoration source draft');
      const other=await api('POST','agents',{title:'Restoration other draft'});trace.other=other.id;
      await select(other);assert.equal(await page.locator('.cv-inline-ask').count(),0);await input.fill('other owner draft');
      await select(agent);assert.equal(await input.inputValue(),'unsent restoration source draft');await card.waitFor();
      await card.getByRole('button',{name:'Close Ask card',exact:true}).click();await input.fill('');
    });
    await check('older human Asks automatically page their own real endpoint with a stable visible history anchor and exhaustion',async()=>{
      const owner=await api('POST','agents',{title:'Restoration older Asks'});trace.older={owner:owner.id,callbacks:[]};
      const ask=async index=>{const question=`UI lifecycle restoration older Ask ${String(index).padStart(3,'0')}.`;const ids=await api('POST',`agents/${owner.id}/ask`,{question,options:[]});const callback=await until(()=>api('GET',`callbacks/${ids.callback_id}`),row=>row.status==='fulfilled','real older Ask '+index);trace.older.callbacks.push(callback);};
      await ask(0);await ask(1);
      const firstTime=Math.max(...trace.older.callbacks.map(callback=>callback.created_at));
      await until(()=>Date.now()/1000,time=>Math.floor(time)>firstTime,'history marker follows early Ask timestamps');
      const text='UI lifecycle restoration anchor.\n\n'+Array.from({length:55},(_,index)=>`Restoration anchor paragraph ${index}: ${'durable reading context '.repeat(8)}`).join('\n\n');
      const sent=await api('POST',`agents/${owner.id}/priority`,{payload:text});await awaitProcessed(sent.id);
      const history=await api('GET',`agents/${owner.id}/history?limit=100&order=asc`);trace.older.history=history;
      const anchor=history.find(row=>row.message_id===sent.id);assert(anchor,'canonical long user anchor');
      await until(()=>Date.now()/1000,time=>Math.floor(time)>anchor.created_at,'later Ask timestamps follow history marker');
      for(let index=2;index<52;index++)await ask(index);
      const canonical=await api('GET',`agents/${owner.id}/asked-questions?limit=100&offset=0`);assert.equal(canonical.length,52);trace.older.canonical=canonical;
      assert(canonical.some(row=>row.id===trace.older.callbacks[0].id),'real oldest callback is retained');
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
      const hold=await holdRealResponse(page,'**/api/v1/agents/**/asked-questions?**',request=>{const url=new URL(request.url());return url.pathname===`/api/v1/agents/${owner.id}/asked-questions`&&url.searchParams.get('offset')==='50';});
      try {
        const mark=trace.requests.length;await select(owner);
        await until(()=>transcript().locator('.cv-ask-question').count(),count=>count===50,'fresh initial fifty-Ask window');
        assert.equal(await page.getByRole('button',{name:'Load older asks',exact:true}).count(),0,'no composer footer substitute');
        await transcript().evaluate(node=>{node.scrollTop=150;node.dispatchEvent(new Event('scroll'));});
        await until(hold.captured,Boolean,'actual offset-fifty response held');
        await transcript().evaluate(node=>{node.scrollTop=150;node.dispatchEvent(new Event('scroll'));});
        const before=await transcript().evaluate((node,id)=>{const entry=node.querySelector(`[data-entry-id="${id}"]`);return{top:node.scrollTop,offset:entry.getBoundingClientRect().top-node.getBoundingClientRect().top};},sent.id);
        await hold.release();
        await until(()=>transcript().locator('.cv-ask-question').count(),count=>count===52,'automatic older Ask page merged');
        const after=await transcript().evaluate((node,id)=>{const entry=node.querySelector(`[data-entry-id="${id}"]`);return{top:node.scrollTop,offset:entry.getBoundingClientRect().top-node.getBoundingClientRect().top};},sent.id);
        assert(Math.abs(after.offset-before.offset)<=2,'visible canonical history anchor survives independent Ask prepend');
        trace.older.anchor={before,after};
        assert.deepEqual((await transcript().locator('.cv-ask-question').allTextContents()).sort(),canonical.map(row=>row.question).sort(),'every canonical full question once');
        assert.deepEqual((await transcript().locator('.cv-ask-answer').allTextContents()).sort(),canonical.map(row=>row.response_payload).sort(),'every canonical full answer once');
        const count=()=>trace.requests.slice(mark).filter(request=>request.path===`/api/v1/agents/${owner.id}/asked-questions`&&new URLSearchParams(request.query).get('offset')==='50').length;
        assert.equal(count(),1,'one request per independent cursor');
        for(let index=0;index<4;index++)await transcript().evaluate(node=>{node.scrollTop=0;node.dispatchEvent(new Event('scroll'));});
        await page.waitForTimeout(250);assert.equal(count(),1,'exhausted Ask page does not loop');
        assert.equal(await page.getByRole('button',{name:'Load older asks',exact:true}).count(),0);
      } finally {await hold.release();}
      await select(agent);
    });
    await check('canonical header and resizing Loadout keep the real transcript, composer and Jump column aligned',async()=>{
      await select(agent);await page.setViewportSize({width:1440,height:1000});
      const drawer=page.locator('.ui-shell-loadout');
      const info=page.locator('.ui-shell-info');
      assert.equal(await page.locator('.ui-shell-header').getByRole('button',{name:'Ask',exact:true}).count(),0);
      assert.equal(await page.locator('.ui-shell-header').getByRole('button',{name:'Loadout',exact:true}).count(),0);
      assert.equal(await page.getByRole('button',{name:'Agent actions',exact:true}).count(),0);
      const infoBox=await info.boundingBox();assert.equal(infoBox.width,28);assert.equal(infoBox.height,28);
      await input.fill('restoration retained composer draft');
      const capture=async label=>{
        await transcript().evaluate(node=>{node.scrollTop=Math.min(150,node.scrollHeight-node.clientHeight-100);node.dispatchEvent(new Event('scroll'));});
        const jump=page.getByRole('button',{name:'Jump to latest',exact:true});await jump.waitFor();
        const pose=await page.evaluate(()=>{
          const rect=selector=>{const node=document.querySelector(selector),r=node.getBoundingClientRect();return{left:r.left,right:r.right,top:r.top,bottom:r.bottom,width:r.width,height:r.height,center:r.left+r.width/2};};
          const port=document.querySelector('.cv-transcript'),button=document.querySelector('.cv-jump button'),b=button.getBoundingClientRect();
          return{header:rect('.ui-shell-header'),composer:rect('.ui-shell-composer'),content:rect('.cv-transcript-content'),port:rect('.cv-transcript'),drawer:rect('.ui-shell-loadout'),jump:rect('.cv-jump button'),hit:document.elementFromPoint(b.x+b.width/2,b.y+b.height/2)?.closest('button')===button,horizontal:port.scrollWidth-port.clientWidth};
        });
        assert(Math.abs(pose.jump.center-pose.composer.center)<=1,'Jump follows actual column, not full-pane midpoint');
        assert(Math.abs(pose.content.left-pose.composer.left)<=1);
        assert.equal(pose.hit,true);assert(pose.horizontal<=1);assert(pose.composer.bottom<=page.viewportSize().height);
        trace.poses.push({label,viewport:page.viewportSize(),...pose});
        await page.screenshot({path:path.join(output,`restoration-${label}.png`)});
      };
      await capture('wide-closed');await info.click();
      await until(()=>drawer.evaluate(node=>node.getBoundingClientRect().width),width=>Math.abs(width-410)<=1,'canonical default drawer width');
      assert.equal(await drawer.getAttribute('role'),'complementary');assert.equal(await info.evaluate(node=>node.inert),true);
      assert.equal(await drawer.locator('.ui-shell-loadout-name h2').textContent(),agent.title);
      assert.equal(await drawer.locator('.ui-shell-loadout-scroll').count(),1);
      const resize=drawer.getByRole('separator',{name:'Resize Loadout',exact:true});await resize.focus();await page.keyboard.press('End');
      await until(()=>resize.getAttribute('aria-valuenow'),value=>Number(value)===620,'keyboard resize upper bound');
      await until(()=>drawer.evaluate(node=>node.getBoundingClientRect().width),width=>Math.abs(width-620)<=1,'upper width painted');
      const box=await resize.boundingBox(),edge=(await drawer.boundingBox()).x+(await drawer.boundingBox()).width;await page.mouse.move(box.x+box.width/2,box.y+box.height/2);await page.mouse.down();await page.mouse.move(edge-525,box.y+box.height/2);await page.mouse.up();
      await until(()=>resize.getAttribute('aria-valuenow'),value=>Math.abs(Number(value)-525)<=1,'pointer resize configured 525');
      await capture('wide-drawer-525');await resize.focus();await page.keyboard.press('ArrowLeft');
      const plus=Number(await resize.getAttribute('aria-valuenow'));assert.equal(plus,545,'keyboard grows by twenty');
      const r=await resize.boundingBox();await page.mouse.move(r.x+r.width/2,r.y+50);await page.mouse.down();await page.mouse.move(edge-527,r.y+50);await page.mouse.up();
      await until(()=>resize.getAttribute('aria-valuenow'),value=>Math.abs(Number(value)-527)<=1,'pointer resize configured 527');
      await capture('wide-drawer-527');
      await drawer.getByRole('button',{name:'Close Loadout',exact:true}).click();
      await until(()=>info.evaluate(node=>!node.hasAttribute('inert')&&document.activeElement===node),Boolean,'Info fades back and restores focus only after measured close');
      await info.click();await until(()=>drawer.evaluate(node=>node.getBoundingClientRect().width),width=>Math.abs(width-527)<=1,'per-device width retained');
      await drawer.getByRole('button',{name:'Close Loadout',exact:true}).click();await until(()=>info.isEnabled(),Boolean,'Info available');
      await page.setViewportSize({width:960,height:720});await until(()=>info.getAttribute('inert'),value=>value===null,'closed animation settled');await info.click();
      assert.equal(await drawer.getAttribute('role'),'dialog');assert.equal(await drawer.getAttribute('aria-modal'),'true');
      await until(()=>drawer.evaluate(node=>node.contains(document.activeElement)),Boolean,'narrow drawer receives focus');
      await page.keyboard.press('Tab');assert(await drawer.evaluate(node=>node.contains(document.activeElement)),'narrow focus stays in drawer');
      await page.keyboard.press('Escape');await until(()=>info.evaluate(node=>document.activeElement===node),Boolean,'narrow Escape restores Info');
      await page.setViewportSize({width:1440,height:1000});assert.equal(await input.inputValue(),'restoration retained composer draft');await input.fill('');
    });
    await check('accepted agent context menu opens without selection and chosen cross-agent actions respect dirty configuration',async()=>{
      await select(agent);await input.fill('context menu retained chat draft');
      const other=await api('GET',`agents/${trace.other}`),row=page.locator(`.ui-shell-agent-row[data-agent-id="${other.id}"]`).first();
      await row.click({button:'right'});const menu=page.getByRole('menu',{name:`${other.title} actions`,exact:true});await menu.waitFor();
      assert.equal(await transcript().getAttribute('id'),`production-history-${agent.id}`);assert.equal(await input.inputValue(),'context menu retained chat draft');
      await page.keyboard.press('Escape');await until(()=>row.evaluate(node=>document.activeElement===node),Boolean,'context menu returns keyboard focus to row');
      await row.focus();await page.keyboard.press('Shift+F10');await menu.waitFor();
      await page.setViewportSize({width:390,height:844});await page.setViewportSize({width:312,height:844});
      await until(()=>menu.boundingBox(),box=>box.x>=0&&box.x+box.width<=312&&box.y>=0&&box.y+box.height<=844,'open menu clamps after viewport resize');
      await page.keyboard.press('Escape');await page.setViewportSize({width:1440,height:1000});
      await page.getByRole('button',{name:'Open Loadout',exact:true}).click();
      const drawer=page.locator('.ui-shell-loadout'),instructions=drawer.getByLabel('Agent instructions',{exact:true});await until(()=>instructions.isEnabled(),Boolean,'canonical instructions ready');
      const initial=await instructions.inputValue();await instructions.fill(initial+'\nrestoration dirty guard');
      await row.click({button:'right'});await menu.waitFor();assert.equal(await transcript().getAttribute('id'),`production-history-${agent.id}`);
      assert.equal(await page.getByRole('dialog',{name:'Unapplied changes',exact:true}).count(),0,'opening context menu is not navigation');
      await menu.getByRole('menuitem',{name:'Ask agent',exact:true}).click();
      const guard=page.getByRole('dialog',{name:'Unapplied changes',exact:true});await guard.waitFor();
      assert.equal(await transcript().getAttribute('id'),`production-history-${agent.id}`);assert.equal(await input.inputValue(),'context menu retained chat draft');
      await guard.getByRole('button',{name:'Keep editing',exact:true}).click();assert.equal(await instructions.inputValue(),initial+'\nrestoration dirty guard');
      await instructions.fill(initial);await drawer.getByRole('button',{name:'Close Loadout',exact:true}).click();
      await row.click({button:'right'});await menu.getByRole('menuitem',{name:'Ask agent',exact:true}).click();
      await until(()=>transcript().getAttribute('id'),id=>id===`production-history-${other.id}`,'chosen Ask selects only after admission');
      assert.equal(await input.inputValue(),'/ask other owner draft');
      await select(agent);assert.equal(await input.inputValue(),'context menu retained chat draft');await input.fill('');
    });

  } finally {
    page.off('request',requestListener);
    fs.writeFileSync(path.join(output,'restoration-lifecycle.json'),JSON.stringify(trace,null,2));
  }
}
module.exports={runRestoration};
