const assert=require('node:assert/strict');
const fs=require('node:fs');const path=require('node:path');const crypto=require('node:crypto');
const{withResponse}=require('./ui-observe-response.cjs');
const{cleanupAgents}=require('./ui-cleanup-agents.cjs');

module.exports.runDailyConversation=async({page,context,api,check,until,agent,output,awaitProcessed})=>{
  assert.equal(new URL(page.url()).hostname,'127.0.0.1','disposable runtime only');
  const report={kind:'actual isolated runtime; scripted model only',poses:[],errors:[]};
  const errors=error=>report.errors.push(String(error));page.on('pageerror',errors);
  let workingTarget,workingSent;const created=[];const original=await page.viewportSize();const reduced=await page.evaluate(()=>matchMedia('(prefers-reduced-motion: reduce)').matches);const sidebar=await page.evaluate(()=>localStorage.getItem('saturn_ui_sidebar_collapsed'));const sidebarCollapsed=await page.getByRole('button',{name:'Expand sidebar',exact:true}).count()>0;const retries=[];const requestListener=request=>{if(request.method()==='POST'&&new URL(request.url()).pathname.endsWith('/retry'))retries.push(new URL(request.url()).pathname);};page.on('request',requestListener);
  const hideNavigation=async()=>{const backdrop=page.getByRole('button',{name:'Close navigation',exact:true});if(await backdrop.count()){const box=await backdrop.boundingBox();await backdrop.click({position:{x:box.width-4,y:box.height/2}});await until(()=>backdrop.count(),n=>n===0,'overlay dismissed');}};
  const select=async target=>{const expand=page.getByRole('button',{name:'Expand sidebar',exact:true});if(await expand.count())await expand.click();const row=page.locator(`.ui-shell-agent-row[data-agent-id="${target.id}"]`).first();await row.click();await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${target.id}`,'correct daily conversation');await hideNavigation();};
  const fresh=async name=>{const target=await api('POST','agents',{title:'UI daily '+name});created.push(target);await until(()=>page.locator(`.ui-shell-agent-row[data-agent-id="${target.id}"]`).count(),n=>n>0,'fixture agent SSE');await select(target);return target;};
  const send=async(target,payload)=>{const sent=await api('POST',`agents/${target.id}/priority`,{payload});return sent;};
  const rows=target=>api('GET',`agents/${target.id}/history?limit=100&order=asc`);
  const waitDone=async(target,sent)=>{await awaitProcessed(sent.id);await until(()=>api('GET','graph'),graph=>graph.nodes.some(node=>node.id===target.id&&node.status==='idle'),'agent idle');};
  const snapshot=async label=>report.poses.push({label,...await page.evaluate(()=>{const read=selector=>{const n=document.querySelector(selector);if(!n)return null;const c=getComputedStyle(n),r=n.getBoundingClientRect();return{fontSize:c.fontSize,lineHeight:c.lineHeight,fontFamily:c.fontFamily,width:r.width,scrollWidth:n.scrollWidth,clientWidth:n.clientWidth}};return{working:read('.cv-working'),prose:read('.cv-markdown p'),code:read('.cv-markdown pre code'),inline:read('.cv-markdown p code'),table:read('.cv-markdown table'),overflow:document.documentElement.scrollWidth>innerWidth}})});
  try{
    await page.setViewportSize({width:1440,height:1000});await hideNavigation();
    await check('daily Working Saturn follows real working-to-idle and reduced-motion lifecycles',async()=>{
      const target=workingTarget=await fresh('working proof');
      const pending=workingSent=await send(target,'UI lifecycle daily working.');
      await page.locator('.cv-working').waitFor();
      const orbit=page.locator('.cv-working-orbit');await orbit.waitFor();
      assert.equal(await page.locator('.cv-working-planet').getAttribute('aria-hidden'),'true');
      assert.match(await orbit.evaluate(node=>getComputedStyle(node).animationName),/saturn/);
      await snapshot('working');await page.screenshot({path:path.join(output,'daily-working.png')});
      const planet=page.locator('.cv-working-planet'),normal=[],staticFrames=[];
      const capture=async(label,values)=>{const bytes=await planet.screenshot();values.push(crypto.createHash('sha256').update(bytes).digest('hex'));fs.writeFileSync(path.join(output,label+'.png'),bytes);};
      await capture('daily-working-motion-0',normal);await page.waitForTimeout(700);await capture('daily-working-motion-1',normal);assert.notEqual(normal[0],normal[1],'Saturn pixels visibly animate');
      await page.emulateMedia({reducedMotion:'reduce'});
      assert.equal(await orbit.evaluate(node=>getComputedStyle(node).animationName),'none');
      await capture('daily-working-static-0',staticFrames);await page.waitForTimeout(250);await capture('daily-working-static-1',staticFrames);assert.equal(staticFrames[0],staticFrames[1],'reduced Saturn remains static');report.workingMotion={normal,reduced:staticFrames};
      await page.emulateMedia({reducedMotion:'no-preference'});
      await waitDone(target,pending);await until(()=>page.locator('.cv-working').count(),n=>n===0,'Working removed on actual idle');
      assert.equal(await page.locator('.cv-working-orbit').count(),0);
    });
    await check('daily prose code and tables retain agreed readable typography at desktop and narrow widths',async()=>{
      assert(workingTarget&&workingSent,'working fixture admission');await select(workingTarget);await waitDone(workingTarget,workingSent);
      await page.locator('.cv-markdown table').waitFor();await page.evaluate(()=>document.fonts.ready);
      for(const width of [1440,390]){
        await page.setViewportSize({width,height:900});await hideNavigation();await page.evaluate(()=>document.fonts.ready);await snapshot('typography-'+width);
        const pose=report.poses.at(-1);assert.equal(pose.prose.fontSize,'14px');assert.equal(pose.table.fontSize,'14px');assert.equal(pose.code.fontSize,'13px');assert.equal(pose.inline.fontSize,'13px');assert.equal(pose.prose.lineHeight,'21.7px');assert.equal(pose.overflow,false);
        await page.screenshot({path:path.join(output,`daily-typography-${width}.png`)});
      }
      report.workingHistory=await rows(workingTarget);
    });
    for(const[grouped,marker]of [[false,'UI lifecycle daily single tool.'],[true,'UI lifecycle daily grouped tools.']]){
      await check('daily '+(grouped?'grouped tool success/failure':'single tool completion')+' updates retained activity lines with details',async()=>{
        await page.setViewportSize({width:1440,height:1000});await hideNavigation();
        const target=await fresh(grouped?'grouped tools proof':'single tool proof');const sent=await send(target,marker);
        const activity=page.locator('.cv-activity').filter({hasText:'Called bash'}).last();await activity.waitFor();
        if(grouped)await until(()=>activity.locator('.cv-activity-event').count(),n=>n===2,'two canonical pending tool lines');
        const id=await activity.getAttribute('id');const summary=activity.locator(':scope > summary');
        await summary.click();await summary.focus();
        await page.evaluate(id=>{const n=document.getElementById(id);window.dailyToolIdentity={node:n,summary:n.querySelector(':scope > summary'),top:n.getBoundingClientRect().top,height:n.querySelector(':scope > summary').getBoundingClientRect().height};},id);
        await waitDone(target,sent);
        const retained=page.locator('#'+id);await until(()=>retained.locator(':scope > summary').innerText(),text=>text.includes('Completed bash')&&(!grouped||text.includes('Failed bash')),'canonical tool completion rendered');assert.equal(await retained.count(),1);
        const identity=await page.evaluate(id=>{const n=document.getElementById(id),old=window.dailyToolIdentity;return{sameNode:n===old.node,sameSummary:n?.querySelector(':scope > summary')===old.summary,open:n?.open,height:n?.querySelector(':scope > summary').getBoundingClientRect().height,oldHeight:old.height};},id);
        assert(identity.sameNode&&identity.sameSummary&&identity.open);assert.equal(identity.height,identity.oldHeight);
        assert.equal(await retained.locator('.cv-activity-event').count(),grouped?2:0,'response does not add a second activity line');
        assert.match(await retained.locator(':scope > summary').innerText(),/Completed bash/);
        if(grouped)assert.match(await retained.locator(':scope > summary').innerText(),/Failed bash/);
        for(const detail of await retained.locator('.cv-activity-event details').all())if(await detail.getAttribute('open')===null)await detail.locator(':scope > summary').click();
        const detailText=await retained.innerText();assert.match(detailText,/Arguments/);assert.match(detailText,/Result/);assert.match(detailText,/daily synthetic success/);if(grouped)assert.match(detailText,/timed out/);
        report.poses.push({label:grouped?'grouped-tools':'single-tool',id,identity,history:await rows(target)});
      });
    }
    await check('daily eligible failed Retry dispatches once without a confirmation or result dialog',async()=>{
      await page.setViewportSize({width:1440,height:1000});await hideNavigation();const target=await fresh('retry proof');
      const marker='UI lifecycle daily retry:'+target.id+'.';await send(target,marker);
      await until(()=>api('GET','graph'),graph=>graph.nodes.some(node=>node.id===target.id&&node.status==='errored'),'scripted first model request fails');
      const retry=page.getByRole('button',{name:'Retry',exact:true}).first();await retry.waitFor();
      const response=await withResponse(page,r=>r.request().method()==='POST'&&new URL(r.url()).pathname===`/api/v1/agents/${target.id}/retry`,()=>retry.click());
      assert.equal(response.status(),200);assert.equal(await page.locator('dialog[open]').count(),0);assert.equal(retries.filter(url=>url===`/api/v1/agents/${target.id}/retry`).length,1);
      await until(()=>rows(target),history=>history.some(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes(marker)),'explicit retry produced a canonical response');
      await until(()=>api('GET','graph'),graph=>graph.nodes.some(node=>node.id===target.id&&node.status==='idle'),'explicit retry recovers');
      assert.equal(await page.locator('dialog[open]').count(),0);
      const history=await rows(target);assert(history.some(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes(marker)));
      report.retry={agent:target.id,history};
    });
  }finally{
    const cleanup=[];const restore=async(label,action)=>{try{await action();}catch(error){cleanup.push({label,error:error.message});}};
    await restore('retry dialog',async()=>{const dialog=page.getByRole('dialog',{name:'Retry agent?',exact:true});if(await dialog.count())await dialog.getByRole('button',{name:'Cancel',exact:true}).click();});
    await restore('owned agent cleanup',async()=>{const result=await cleanupAgents({request:context.request,baseURL:page.url(),ids:created.map(target=>target.id)});report.agentCleanup=result;assert.deepEqual(result.failures,[]);});
    await restore('viewport',()=>page.setViewportSize(original));await restore('motion',()=>page.emulateMedia({reducedMotion:reduced?'reduce':'no-preference'}));await restore('current agent',()=>select(agent));
    await restore('sidebar',async()=>{const toggle=page.getByRole('button',{name:sidebarCollapsed?'Collapse sidebar':'Expand sidebar',exact:true});if(await toggle.count())await toggle.click();await page.evaluate(sidebar=>{if(sidebar===null)localStorage.removeItem('saturn_ui_sidebar_collapsed');else localStorage.setItem('saturn_ui_sidebar_collapsed',sidebar);},sidebar);});
    report.cleanup=cleanup;page.off('pageerror',errors);page.off('request',requestListener);
    fs.writeFileSync(path.join(output,'daily-conversation.json'),JSON.stringify(report,null,2));
    await check('daily conversation restores its disposable agents preferences viewport and current agent',async()=>assert.deepEqual(cleanup,[]));
  }
  assert.deepEqual(report.errors,[],'new conversation browser context errors');
};
