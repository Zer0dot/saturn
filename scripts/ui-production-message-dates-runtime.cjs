const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');

async function runMessageDates({page,context,api,check,until,agent,output,awaitProcessed}) {
  const receipt={boundary:'real authenticated history.created_at; browser-local existing date formatter',records:[],poses:[]};
  const viewport=page.viewportSize(),dispatcher=await api('GET','dispatcher/status');let owner;
  const select=async target=>{
    await page.locator(`.ui-shell-agent-row[data-agent-id="${target.id}"]`).first().click();
    await until(()=>page.locator('.cv-transcript').getAttribute('id'),id=>id===`production-history-${target.id}`,'recorded-date conversation selected');
  };
  const save=()=>fs.writeFile(path.join(output,'message-dates.json'),JSON.stringify(receipt,null,2));
  try {
    owner=await api('POST','agents',{title:'UI recorded message date proof'});
    await check('recorded chat dates use canonical persisted timestamps and share Copy and Fork hover and focus rules',async()=>{
      await api('POST','dispatcher/pause',{});await select(owner);
      const sent=await api('POST',`agents/${owner.id}/inbox`,{payload:'UI lifecycle recorded dates.'});
      await page.locator(`.cv-queue-item[data-queue-id="${sent.id}"]`).waitFor();
      assert.equal(await page.locator('.cv-queue .cv-message-date').count(),0,'queued and optimistic messages do not invent recorded dates');
      await api('POST','dispatcher/resume',{});await awaitProcessed(sent.id);
      const history=await until(()=>api('GET',`agents/${owner.id}/history?limit=100&order=asc`),rows=>rows.some(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes('UI lifecycle recorded dates.')),'actual dated assistant response persisted');
      const dateRows=history.filter(row=>row.role.toLowerCase()==='assistant'||row.message_id===sent.id);
      assert(dateRows.some(row=>row.message_id===sent.id));assert(dateRows.some(row=>row.role.toLowerCase()==='assistant'));
      for(const row of dateRows){
        assert(Number.isFinite(row.created_at)&&row.created_at>0);
        const id=row.message_id||`history-${row.seq}`;
        const entry=page.locator(`.cv-transcript [data-entry-id="${id}"]`),date=entry.locator('time.cv-message-date');
        await date.waitFor({state:'attached'});
        const expected=await page.evaluate(seconds=>{const date=new Date(seconds*1000);return{datetime:date.toISOString(),label:date.toLocaleString('en-US',{weekday:'short',month:'short',day:'numeric',hour:'numeric',minute:'2-digit'})};},row.created_at);
        assert.equal(await date.getAttribute('datetime'),expected.datetime);assert.equal(await date.getAttribute('title'),expected.datetime);assert.equal(await date.textContent(),expected.label);
        assert.equal(await entry.getByRole('button',{name:'Copy message',exact:true}).count(),1);assert.equal(await entry.getByRole('button',{name:'Fork from here',exact:true}).count(),1);
        assert.equal(await date.evaluate(node=>node.parentElement.classList.contains('cv-message-actions')),true);
        receipt.records.push({id,role:row.role,created_at:row.created_at,...expected});
      }
      const human=page.locator(`.cv-human[data-message-id="${sent.id}"]`),actions=human.locator(':scope > .cv-message-actions');
      await page.locator('#production-composer-text').focus();await page.mouse.move(1430,990);
      await until(()=>actions.evaluate(node=>getComputedStyle(node).opacity),value=>value==='0','human date follows hidden action state');
      await human.hover();await until(()=>actions.evaluate(node=>getComputedStyle(node).opacity),value=>value==='1','hover reveals shared actions and date');
      await human.getByRole('button',{name:'Copy message',exact:true}).focus();await page.mouse.move(1430,990);
      assert.equal(await actions.evaluate(node=>getComputedStyle(node).opacity),'1','keyboard focus keeps date and actions visible');
      for(const width of [1440,1037,390,320]){
        await page.setViewportSize({width,height:900});
        const collapse=page.getByRole('button',{name:'Collapse sidebar',exact:true});if(width<900&&await collapse.count())await collapse.click();
        await human.scrollIntoViewIfNeeded();await human.getByRole('button',{name:'Copy message',exact:true}).focus();
        const pose=await human.evaluate(node=>{
          const rect=n=>{const r=n.getBoundingClientRect();return{left:r.left,right:r.right,top:r.top,bottom:r.bottom,width:r.width,height:r.height};};
          const actions=node.querySelector('.cv-message-actions'),date=actions.querySelector('time');
          return{width:innerWidth,viewport:document.documentElement.clientWidth,horizontal:document.documentElement.scrollWidth-document.documentElement.clientWidth,actions:rect(actions),date:rect(date),opacity:getComputedStyle(actions).opacity,buttons:[...actions.querySelectorAll('button')].map(rect)};
        });
        receipt.poses.push(pose);await save();
        assert(pose.actions.left>=-1&&pose.actions.right<=pose.viewport+1);assert(pose.date.left>=pose.actions.left-1&&pose.date.right<=pose.actions.right+1);assert(pose.horizontal<=1);assert.equal(pose.opacity,'1');
        for(const button of pose.buttons)assert(button.width>=24&&button.left>=pose.actions.left-1&&button.right<=pose.actions.right+1);
        await page.screenshot({path:path.join(output,`message-dates-${width}.png`)});
      }
      const auth=await context.storageState(),touch=await context.browser().newContext({storageState:auth,viewport:{width:390,height:844},hasTouch:true,isMobile:true});
      try {
        await touch.addInitScript(origin=>{if(location.origin===origin)localStorage.setItem('saturn_ui_sidebar_collapsed','true');},new URL(page.url()).origin);
        const target=await touch.newPage();await target.goto(page.url());await target.locator('.cv-transcript').waitFor();
        const entry=target.locator(`.cv-human[data-message-id="${sent.id}"]`);await entry.waitFor();
        assert.equal(await entry.locator('time').textContent(),receipt.records.find(row=>row.id===sent.id).label);
        assert.equal(await entry.locator('.cv-message-actions').evaluate(node=>getComputedStyle(node).opacity),'1','touch shares the existing always-visible actions rule');
        await target.screenshot({path:path.join(output,'message-dates-touch.png')});
      } finally {await touch.close();}
      await save();
    });
  } finally {
    if(viewport)await page.setViewportSize(viewport);await api('POST',dispatcher.paused?'dispatcher/pause':'dispatcher/resume',{});
    if(owner)await api('POST',`agents/${owner.id}/terminate`);await select(agent);await save();
  }
}
module.exports={runMessageDates};
