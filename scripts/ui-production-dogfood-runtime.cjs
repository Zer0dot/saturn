// Browser observations only; REST, SSE and lifecycle are the isolated runtime's.
const fs = require('node:fs');
const path = require('node:path');

async function lifecycleTrace(page, output) {
  const events = [], frames = [];
  await page.exposeBinding('__dogfoodRecordFrame', (_source, frame) => {frames.push(frame);});
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('Network.enable');
  cdp.on('Network.eventSourceMessageReceived', event => {
    events.push({kind:'sse', at:Date.now(), monotonic:event.timestamp,
      event:event.eventName, data:event.data});
  });
  page.on('request', request => {
    if (request.method() === 'POST' && /\/api\/v1\/agents\/[^/]+\/(priority|inbox)/.test(request.url()))
      events.push({kind:'send', at:Date.now(), method:request.method(), url:request.url()});
  });
  page.on('response', async response => {
    const url = response.url();
    if (!/\/api\/v1\/(agents|graph)(\/|\?|$)/.test(url)) return;
    const row = {kind:'ack', at:Date.now(), status:response.status(), url};
    events.push(row);
    try { row.body = await response.json(); } catch { /* Non-JSON lifecycle responses have no body. */ }
  });
  await page.addInitScript(() => {
    window.__dogfoodFrames = [];
    let last = '';
    const frame = () => {
      const statuses = Array.from(document.querySelectorAll('.ui-shell-agent-row')).map(button => ({
        id:button.dataset.agentId, name:button.getAttribute('aria-label'),
        selected:button.getAttribute('aria-current'),
        status:button.querySelector('.ui-shell-row-status')?.className,
        orbits:[...button.querySelectorAll('.ui-shell-exec-orbit')].map(node=>({opacity:getComputedStyle(node).opacity,connected:node.isConnected})),
      }));
      const value = JSON.stringify({statuses, header:document.querySelector('.ui-shell-header')?.textContent,
        working:!!document.querySelector('.cv-working')});
      if (value !== last) {
        const sample={kind:'render',at:Date.now(),timeOrigin:performance.timeOrigin,performance:performance.now(),value:JSON.parse(value)};
        window.__dogfoodFrames.push(sample);
        window.__dogfoodRecordFrame(sample).catch(error=>console.error('Dogfood trace delivery failed: '+error.message));
        last = value;
      }
      requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
  });
  return async () => {
    fs.writeFileSync(path.join(output,'dogfood-lifecycle.json'), JSON.stringify({events,frames},null,2));
    await cdp.detach();
  };
}

async function geometry(page, label) {
  return page.evaluate(label => ({label, at:Date.now(), viewport:{width:innerWidth,height:innerHeight},
    nodes:Object.fromEntries(['.ui-shell-conversation','.cv-fill-parent','.cv-transcript','.cv-transcript-content',
      '.cv-jump','.cv-queue','.ui-shell-composer','.cv-working'].map(selector => {
      const node = document.querySelector(selector);
      if (!node) return [selector,null];
      const rect = node.getBoundingClientRect(), css = getComputedStyle(node);
      return [selector,{x:rect.x,y:rect.y,width:rect.width,height:rect.height,bottom:rect.bottom,
        scrollTop:node.scrollTop,scrollHeight:node.scrollHeight,clientHeight:node.clientHeight,
        background:css.backgroundColor,overflow:css.overflow,margin:css.margin,padding:css.padding,
        position:css.position,flex:css.flex}];
    }))}),label);
}
function historyAskTimeline(rows, callback) {
  const ask = 'ask-'+callback.id;
  const timeline = [...rows.map(row=>({id:row.message_id||'history-'+row.seq,at:row.created_at})),
    {id:ask,at:callback.created_at,activity:true},
    {id:ask+'-answer',at:Math.max(callback.created_at,callback.resolved_at),activity:true}]
    .sort((a,b)=>a.at-b.at);
  const entries=[];
  for(const entry of timeline){
    const previous=entries.at(-1);
    if(entry.activity&&previous?.activity)previous.events.push(entry.id);
    else entries.push({...entry,events:entry.activity?[entry.id]:[]});
  }
  return {ids:entries.map(entry=>entry.id),groups:entries.filter(entry=>entry.activity)};
}

module.exports = {lifecycleTrace,geometry,historyAskTimeline};

module.exports.runConversationDogfood = async ({page,api,check,until,agent:original,awaitProcessed,output,uploads}) => {
  const assert = require('node:assert/strict');
  const {holdRealResponse} = require('./ui-held-response.cjs');
  const transcript = () => page.locator('.cv-transcript');
  const composer = () => page.locator('.cv-composer-text');
  const select = async agent => {
    await page.locator('.ui-shell-agent-row').filter({hasText:agent.title}).first().click();
    await until(()=>page.locator('.cv-transcript').getAttribute('id'), id=>id===`production-history-${agent.id}`,'dogfood canonical selection');
  };
  const rows = agent => api('GET',`agents/${agent.id}/history?limit=100&order=asc`);
  const completed = async (agent,text) => {
    const sent = await api('POST',`agents/${agent.id}/priority`,{payload:text});
    await awaitProcessed(sent.id);
    await until(()=>rows(agent),rows=>rows.some(row=>JSON.stringify(row.content).includes('Runtime reply retained for: '+text)),text+' durable reply');
  };
  const observed = [];
  const layoutPair = async label => {
    if (await page.locator('.cv-jump button').count()) await page.locator('.cv-jump button').click();
    const following = await geometry(page,label+' following');
    await transcript().evaluate(node=>{node.scrollTop=Math.max(1,node.scrollTop-240);node.dispatchEvent(new Event('scroll'));});
    const jump=page.locator('.cv-jump button');await jump.waitFor();
    const reading=await geometry(page,label+' reading');
    assert(Math.abs(reading.nodes['.cv-transcript'].height-following.nodes['.cv-transcript'].height)<=1,'Jump costs no history height');
    assert(Math.abs(reading.nodes['.cv-transcript'].bottom-reading.nodes['.ui-shell-conversation'].bottom)<=1);
    const zoom=await page.evaluate(()=>Number(getComputedStyle(document.documentElement).zoom)||1);
    assert(reading.nodes['.ui-shell-composer'].y-reading.nodes['.cv-transcript'].bottom<=24*zoom,'only intentional shell gutter');
    assert(reading.nodes['.cv-transcript'].x+reading.nodes['.cv-transcript'].width>=page.viewportSize().width-2,'scrollbar at pane right');
    const content=reading.nodes['.cv-transcript-content'],input=reading.nodes['.ui-shell-composer'];
    const viewport=page.viewportSize();
    assert(input.x>=0&&input.y>=0&&input.x+input.width<=viewport.width+1&&input.bottom<=viewport.height+1,'composer remains inside the effective CSS viewport');
    assert(content.x>=reading.nodes['.cv-transcript'].x-1&&content.x+content.width<=viewport.width+1,'message column is not clipped horizontally');
    assert(Math.abs(content.x-input.x)<=1 && Math.abs(content.width-input.width)<=1,'message/composer axis retained');
    const hit=await jump.evaluate(node=>{
      const r=node.getBoundingClientRect();return {visible:document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)?.closest('button')===node,bottom:r.bottom};
    });
    assert(hit.visible&&hit.bottom<reading.nodes['.ui-shell-composer'].y,'Jump stays hittable above composer');
    await jump.focus();await jump.press('Enter');
    await until(()=>page.locator('.cv-jump').count(),count=>count===0,'keyboard Jump resumes following');
    observed.push({following,reading,hit,zoom});
    fs.writeFileSync(path.join(output,'dogfood-geometry.json'),JSON.stringify(observed,null,2));
  };
  const agent = await api('POST','agents',{title:'Dogfood conversation proof'});
  try {
    await check('D7 automatic older history pagination preserves anchors and stops at exhaustion',async()=>{
      const asked=await api('POST',`agents/${agent.id}/ask`,{question:'UI lifecycle dogfood older Ask.',options:[]});
      const callback=await until(()=>api('GET',`callbacks/${asked.callback_id}`),callback=>callback.status==='fulfilled','real older Ask resolves before later history');
      for (let index=0;index<14;index++) await completed(agent,`UI lifecycle dogfood page-${index}.`);
      await select(original);
      await page.getByRole('button',{name:'Open Settings',exact:true}).click();
      const settings=page.locator('#settings-lane-dialog');
      const category=settings.locator('#settings-category');
      if (await category.isVisible()) await category.selectOption({label:'General'});
      else await settings.getByRole('button',{name:'General',exact:true}).click();
      await page.locator('#production-history-batch').evaluate(input=>{input.value='10';input.dispatchEvent(new Event('input',{bubbles:true}));});
      await settings.getByRole('button',{name:'Close Settings',exact:true}).click();
      const loads=[];
      const record=request=>{const url=new URL(request.url());if(url.pathname===`/api/v1/agents/${agent.id}/history`)loads.push(url.search);};
      page.on('request',record);
      try {
        await select(agent);
        await until(()=>transcript().locator('[data-entry-id]').count(),count=>count>=10,'initial real history batch');
        for(let attempt=0;attempt<5;attempt++){
          if(!await page.locator('.cv-history-start').count())break;
          const before=await transcript().evaluate(node=>({count:node.querySelectorAll('[data-entry-id]').length,
            anchor:node.querySelector('[data-entry-id]')?.dataset.entryId}));
          const anchor=await transcript().evaluate(node=>{
            node.scrollTop=Math.min(150,node.scrollHeight-node.clientHeight);
            const boundary=node.getBoundingClientRect().top;
            const entry=[...node.querySelectorAll('[data-entry-id]')].find(entry=>entry.getBoundingClientRect().bottom>boundary);
            node.dispatchEvent(new Event('scroll'));
            return {id:entry.dataset.entryId,offset:entry.getBoundingClientRect().top-node.getBoundingClientRect().top};
          });
          await until(()=>transcript().locator('[data-entry-id]').count(),count=>count>before.count,'sentinel loads older without button click');
          await until(()=>transcript().evaluate((node,anchor)=>{
            const entry=[...node.querySelectorAll('[data-entry-id]')].find(entry=>entry.dataset.entryId===anchor.id);
            return entry?entry.getBoundingClientRect().top-node.getBoundingClientRect().top:null;
          },anchor),offset=>offset!==null&&Math.abs(offset-anchor.offset)<=2,'prepend retains the old visible entry offset');
        }
        await until(()=>page.locator('.cv-history-start').count(),count=>count===0,'actual history exhausted');
        const canonical=await rows(agent),expected=historyAskTimeline(canonical,callback);
        const actual=await transcript().locator('[data-entry-id]').evaluateAll(nodes=>nodes.map(node=>node.dataset.entryId));
        assert.equal(new Set(actual).size,actual.length,'no duplicate canonical or projected entry');
        assert.deepEqual(actual.filter(id=>!id.startsWith('ask-')),canonical.map(row=>row.message_id||'history-'+row.seq),'every canonical history identity remains in order');
        assert.deepEqual(actual,expected.ids,'Ask groups follow canonical timestamps and adjacent activities only');
        assert.equal(await transcript().locator('.cv-ask-body').count(),2,'one question and one answer event, whether adjacent or separated');
        assert.equal(await transcript().locator('.cv-ask-question').count(),1);
        assert.equal(await transcript().locator('.cv-ask-question').textContent(),callback.question);
        assert.equal(await transcript().locator('.cv-ask-answer').count(),1);
        assert.equal(await transcript().locator('.cv-ask-answer').textContent(),callback.response_payload);
        assert.equal(await transcript().locator(`.cv-ask-body[data-callback-id="${callback.id}"]`).count(),1);
        for(const group of expected.groups){
          assert.equal(await transcript().locator(`[data-entry-id="${group.id}"] .cv-ask-body`).count(),group.events.length,'canonical adjacent-activity group membership');
        }
        observed.push({label:'D7 canonical timeline',callback,expected,actual,history:canonical});
        const cursors=loads.filter(query=>query.includes('before_seq='));
        assert(cursors.length>=2,'at least two automatic pages');
        assert.equal(new Set(cursors).size,cursors.length,'one in-flight/admitted request per cursor');
        const total=loads.length;
        for(let index=0;index<4;index++)await transcript().evaluate(node=>{node.scrollTop=0;node.dispatchEvent(new Event('scroll'));});
        await page.waitForTimeout(200);
        assert.equal(loads.length,total,'no exhausted pagination loop');
        observed.push({label:'D7 pages',loads:[...loads]});
      } finally {page.off('request',record);}
    });
    await check('D7 exhausted top boundary stays clamped with its first row visible after the control is removed',async()=>{
      await select(original);await page.reload();
      await until(()=>page.locator('.cv-transcript').getAttribute('id'), id=>id===`production-history-${original.id}`,'boundary case has fresh conversation memory');
      const loads=[];
      const record=request=>{const url=new URL(request.url());if(url.pathname===`/api/v1/agents/${agent.id}/history`)loads.push(url.search);};
      page.on('request',record);
      const hold=await holdRealResponse(page,`**/api/v1/agents/${agent.id}/history?*`,request=>new URL(request.url()).searchParams.has('before_seq'));
      const boundary=()=>transcript().evaluate(node=>{
        const top=node.getBoundingClientRect().top;
        const entry=[...node.querySelectorAll('[data-entry-id]')].find(entry=>entry.getBoundingClientRect().bottom>top);
        const control=node.querySelector('.cv-history-start');
        return {top:node.scrollTop,id:entry?.dataset.entryId,offset:entry?.getBoundingClientRect().top-top,
          bottom:entry?.getBoundingClientRect().bottom-top,height:node.clientHeight,
          controlHeight:control?control.getBoundingClientRect().height+parseFloat(getComputedStyle(control).marginBottom):0};
      });
      try {
        await select(agent);await transcript().locator('[data-entry-id]').first().waitFor();
        await transcript().evaluate(node=>{node.scrollTop=0;node.dispatchEvent(new Event('scroll'));});
        await until(hold.captured,Boolean,'real boundary page is held before exhausted-control removal');
        await transcript().evaluate(node=>new Promise(resolve=>requestAnimationFrame(()=>{node.scrollTop=0;node.dispatchEvent(new Event('scroll'));requestAnimationFrame(resolve);})));
        await until(boundary,state=>state.top===0,'settled reading position is the top boundary');
        const before=await boundary();assert.equal(before.top,0);assert(before.controlHeight>0&&before.controlHeight<=50);
        await hold.release();
        await until(()=>page.locator('.cv-history-start').count(),count=>count===0,'final older page removes its control');
        const after=await boundary();assert.equal(after.top,0,'top boundary cannot restore a negative scrollTop');
        assert.equal(after.id,before.id,'the same first row remains visible');
        assert(after.offset>=0&&after.bottom<=after.height,'first row remains in the viewport');
        const shift=before.offset-after.offset;
        assert(shift>=0&&shift<=50&&Math.abs(shift-before.controlHeight)<=2,'only the measured bounded control height is removed');
        const count=loads.length;
        for(let index=0;index<4;index++)await transcript().evaluate(node=>{node.scrollTop=0;node.dispatchEvent(new Event('scroll'));});
        await page.waitForTimeout(200);assert.equal(loads.length,count,'no exhausted top-boundary request loop');
        observed.push({label:'D7 top boundary',before,after,shift,loads});
      } finally {await hold.release();page.off('request',record);}
    });
    await check('D7 delayed actual older response cannot replace another selected conversation',async()=>{
      await select(agent);await page.reload();
      await until(()=>page.locator('.cv-transcript').getAttribute('id'), id=>id===`production-history-${agent.id}`,'reload keeps canonical agent');
      await transcript().locator('[data-entry-id]').first().waitFor();
      const hold=await holdRealResponse(page,`**/api/v1/agents/${agent.id}/history?*`,request=>new URL(request.url()).searchParams.has('before_seq'));
      try {
        await transcript().evaluate(node=>{node.scrollTop=0;node.dispatchEvent(new Event('scroll'));});
        await until(hold.captured,Boolean,'real older response held');
        await select(original);
      } finally {await hold.release();}
      assert.equal(await page.locator('.cv-transcript').getAttribute('id'),`production-history-${original.id}`);
      assert(!(await transcript().innerText()).includes('dogfood page-0.'),'foreign older rows rejected');
    });
    await check('D1 D8 reading Jump overlays without shrinking full-pane history or clipping composer',async()=>{
      await select(agent);
      await until(()=>transcript().evaluate(node=>node.scrollHeight>node.clientHeight),Boolean,'history scrollable');
      const viewport=page.viewportSize();
      for(const size of [viewport,{width:390,height:844}]){
        await page.setViewportSize(size);
        if(await page.getByRole('button',{name:'Close navigation',exact:true}).count())await page.getByRole('button',{name:'Collapse sidebar',exact:true}).click();
        await until(()=>page.locator('.ui-shell-main').evaluate(node=>node.inert),value=>!value,'keyboard Jump pose explicitly closes the remembered navigation overlay');
        await layoutPair('viewport '+size.width);
      }
      await page.setViewportSize(viewport);
      fs.writeFileSync(path.join(output,'dogfood-geometry.json'),JSON.stringify(observed,null,2));
    });
    await check('D9 Working remains visible before first token and during tool-only execution',async()=>{
      await select(agent);
      for(const text of ['UI lifecycle dogfood working delay.','UI lifecycle dogfood tool-only.']){
        await composer().fill(text);await page.locator('.cv-send').click();
        await page.locator('.cv-working').waitFor();
        const started=Date.now();
        await page.waitForTimeout(350);
        assert(await page.locator('.cv-working').isVisible(),'no first-token dependency');
        await until(()=>rows(agent),rows=>rows.some(row=>JSON.stringify(row.content).includes('Runtime reply retained for: '+text)),'working case durable reply');
        await until(()=>page.locator('.cv-working').count(),count=>count===0,'authoritative idle removes Working');
        observed.push({label:'D9',text,started,ended:Date.now()});
      }
    });
    await check('D10 canonical pending and returned file markers stay in position without trailing duplicates',async()=>{
      await select(agent);
      const image=uploads.find(upload=>upload.mime_type==='image/png'),document=uploads.find(upload=>upload.mime_type==='application/pdf');
      assert(image?.path&&document?.path,'independent real upload prerequisites exist');
      const payload='UI lifecycle dogfood inline files.\nBefore [attachment:1] middle [attachment:2] after';
      await api('POST','dispatcher/pause',{});
      let sent;
      const inline=async body=>{
        await body.waitFor();
        await until(()=>body.locator('.cv-attachment').count(),count=>count===2,'canonical inline cards finish rendering');
        assert.equal(await body.locator('.cv-attachment').count(),2,'one card at each occurrence, no trailing duplicates');
        const parts=await body.locator('.cv-prose').evaluate(node=>{
          const parts=[];const visit=node=>{
            if(node.nodeType===Node.TEXT_NODE){if(node.textContent)parts.push({file:false,text:node.textContent});return;}
            if(node.classList?.contains('cv-attachment')){parts.push({file:true,text:node.textContent});return;}
            for(const child of node.childNodes)visit(child);
          };visit(node);return parts;
        });
        const index=parts.findIndex(part=>part.file);assert(index>0&&index<parts.length-1);
        assert(parts.slice(0,index).some(part=>part.text.includes('Before')));
        const next=parts.findIndex((part,n)=>n>index&&part.file);assert(next>index);
        assert(parts.slice(index+1,next).some(part=>part.text.includes('middle')));
        assert(parts.slice(next+1).some(part=>part.text.includes('after')));
        assert(!/\[attachment:|\[File:/.test(await body.innerText()),'canonical tokens not exposed as text');
        assert.equal(await body.locator('img').count(),1,'pending/final image uses a thumbnail');
      };
      try {
        sent=await api('POST',`agents/${agent.id}/inbox`,{payload,attachments:[image.path,document.path]});
        const queued=page.locator(`.cv-queue-item[data-queue-id="${sent.id}"] .cv-human`);await queued.waitFor();
        await inline(queued);
        await queued.getByRole('button',{name:/^Preview /}).click();
        const preview=page.locator('#production-file-preview');await preview.waitFor();
        await preview.getByRole('button',{name:/^Close /}).click();
      } finally {await api('POST','dispatcher/resume',{});}
      await awaitProcessed(sent.id);
      await until(()=>rows(agent),rows=>rows.some(row=>JSON.stringify(row.content).includes('Runtime reply retained for: UI lifecycle dogfood inline files.')),'inline file reply persisted');
      await inline(transcript().locator(`.cv-human[data-message-id="${sent.id}"]`));
      const assistant=transcript().locator('.cv-assistant').filter({hasText:'Runtime reply retained for: UI lifecycle dogfood inline files.'});
      await inline(assistant);
      await page.reload();await until(()=>page.locator('.cv-transcript').getAttribute('id'), id=>id===`production-history-${agent.id}`,'inline files after reload');
      await inline(transcript().locator(`.cv-human[data-message-id="${sent.id}"]`));
      await inline(transcript().locator('.cv-assistant').filter({hasText:'Runtime reply retained for: UI lifecycle dogfood inline files.'}));
    });
    await check('D5 inline files preserve Markdown code formatting lists tables and inert links',async()=>{
      await select(agent);
      const image=uploads.find(upload=>upload.mime_type==='image/png');assert(image?.path);
      const canonical=`[File: ${image.path.split('/').pop()} (image/png)]`;
      const payload='UI lifecycle dogfood markdown contexts.\n\n`[attachment:99]`\n\n```text\n'+canonical+'\n```\n\n**Before '+canonical+' after**\n\n- item '+canonical+' end\n\n| Column |\n| --- |\n| cell '+canonical+' end |\n\n['+canonical+'](https://example.com)\n\n[unsafe](javascript:alert(1)) <b title="'+canonical+'">source</b>';
      const sent=await api('POST',`agents/${agent.id}/priority`,{payload});
      await awaitProcessed(sent.id);
      const body=transcript().locator(`.cv-human[data-message-id="${sent.id}"]`);
      await body.waitFor();
      const persisted=(await rows(agent)).find(row=>row.message_id===sent.id);
      assert.equal(persisted.content.length,1,'canonical payload bypasses raw-attachment normalization');
      assert(persisted.content[0].Text.endsWith('\n\n'+payload),'the exact Markdown payload survived REST and persisted history');
      observed.push({label:'D5 canonical history',messageId:sent.id,payload,content:persisted.content});
      assert.equal(await body.locator('code').first().innerText(),'[attachment:99]');
      assert.equal((await body.locator('pre').innerText()).trim(),canonical);
      for(const selector of ['strong','li','td']){
        const container=body.locator(selector);
        assert.equal(await container.locator('.cv-sent-attachment').count(),1,'valid card inside '+selector);
        assert.equal(await container.locator('.cv-sent-attachment').evaluate(node=>node.tagName),'SPAN');
      }
      assert.equal(await body.locator('.cv-sent-attachment').count(),3,'no trailing duplicate or literal-context card');
      const link=body.locator('a');assert.equal(await link.count(),1);
      assert.equal(await link.getAttribute('href'),'https://example.com');
      assert.equal(await link.locator('button').count(),0,'no nested interactive attachments');
      assert.match(await link.innerText(),/\[File:/);
      assert.equal(await body.locator('b,[href^="javascript:"]').count(),0,'raw HTML and unsafe URL remain inert');
      const invalid=await body.locator('.cv-prose').evaluate(root=>[...root.querySelectorAll('p,strong,em,li,td,span')].some(node=>[...node.children].some(child=>['DIV','P'].includes(child.tagName)&&node.tagName!=='LI'&&node.tagName!=='TD')));
      assert.equal(invalid,false,'marker content is phrasing-safe');
    });
    await check('D1 attachment footer stays unclipped at manual height and effective CSS viewport sizes',async()=>{
      await select(agent);
      const viewport=page.viewportSize(),handle=page.getByRole('button',{name:'Composer height',exact:true});
      assert(await transcript().locator('.cv-attachment').count()>0,'real file card history is present');
      try {
        for(const size of [viewport,{width:390,height:844}]){
          await page.setViewportSize(size);
          await handle.focus();await handle.press('ArrowUp');await handle.press('ArrowUp');
          await layoutPair('attachment manual '+size.width);
          await page.setViewportSize({width:Math.round(size.width/1.25),height:Math.round(size.height/1.25)});
          await layoutPair('attachment manual effective CSS viewport at 125% (not browser zoom) '+size.width);
          await page.setViewportSize(size);
          await page.getByRole('button',{name:'Auto size',exact:true}).click();
        }
      } finally {
        await page.setViewportSize(viewport);
        const auto=page.getByRole('button',{name:'Auto size',exact:true});if(await auto.count())await auto.click();
      }
    });
    await check('D11 Fork and Copy share distinct accessible nonoverlapping message hit targets',async()=>{
      await select(agent);
      const source=(await rows(agent)).find(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes('Runtime reply retained for: UI lifecycle dogfood inline files.'));
      assert(source,'canonical inline-file assistant reply exists independently of later Markdown-context messages');
      const sourceId=source.message_id||'history-'+source.seq;
      const row=transcript().locator(`.cv-entry[data-entry-id="${sourceId}"] .cv-assistant`);await row.hover();
      const copy=row.getByRole('button',{name:'Copy message',exact:true}),fork=row.getByRole('button',{name:'Fork from here',exact:true});
      const [a,b]=await Promise.all([copy.boundingBox(),fork.boundingBox()]);assert(a&&b);
      assert(a.x+a.width<=b.x || b.x+b.width<=a.x,'separate hit boxes');
      assert.equal(await fork.locator('svg').count(),1);
      assert.equal((await fork.innerText()).trim(),'Fork From');
      await fork.focus();assert(await fork.evaluate(node=>document.activeElement===node));
      const expected=source.content.map(part=>part.Text||'').join('\n\n');assert(expected.length>0);
      const sentinel='dogfood clipboard sentinel '+sourceId;
      await page.context().grantPermissions(['clipboard-read','clipboard-write']);
      await page.evaluate(value=>navigator.clipboard.writeText(value),sentinel);
      assert.equal(await page.evaluate(()=>navigator.clipboard.readText()),sentinel);
      await copy.click();
      await until(()=>copy.getAttribute('title'),value=>value==='Copied','actual message clipboard promise settles');
      const copied=await page.evaluate(()=>navigator.clipboard.readText());assert.equal(copied,expected);
      observed.push({label:'D11 clipboard',messageId:sourceId,expected,copied,sentinel});
    });
    await check('D12 resize has no glyph but drag keyboard and retained height still work',async()=>{
      await select(agent);
      const handle=page.getByRole('button',{name:'Composer height',exact:true});
      assert.equal(await handle.innerText(),'');
      const before=await composer().evaluate(node=>node.getBoundingClientRect().height);
      await handle.focus();await handle.press('ArrowUp');
      await until(()=>composer().evaluate(node=>node.getBoundingClientRect().height),height=>height>before+20,'keyboard resize retained');
      const box=await handle.boundingBox();assert(box);
      await page.mouse.move(box.x+box.width/2,box.y+box.height/2);await page.mouse.down();
      await page.mouse.move(box.x+box.width/2,box.y-40,{steps:5});await page.mouse.up();
      const height=await composer().evaluate(node=>node.getBoundingClientRect().height);
      await select(original);await select(agent);
      assert(Math.abs(await composer().evaluate(node=>node.getBoundingClientRect().height)-height)<=1);
      await page.getByRole('button',{name:'Auto size',exact:true}).click();
    });
  } finally {
    fs.writeFileSync(path.join(output,'dogfood-geometry.json'),JSON.stringify(observed,null,2));
    await select(original);
  }
};
