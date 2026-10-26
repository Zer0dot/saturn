const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');

async function runNarrowChatLayout({page,api,check,until,agent,output,awaitProcessed}) {
  const receipt=[],viewport=page.viewportSize(),dispatcher=await api('GET','dispatcher/status');let target,queued=[];
  const queueIds=()=>page.locator('.cv-queue-item').evaluateAll(nodes=>nodes.map(node=>node.dataset.queueId).sort());
  const capture=async label=>{
    const state=await page.evaluate(label=>{
      const box=node=>{const r=node.getBoundingClientRect();return{left:r.left,top:r.top,width:r.width,height:r.height,right:r.right,bottom:r.bottom};};
      const outer=document.querySelector('.ui-shell-conversation'),composer=document.querySelector('.ui-shell-composer'),queue=document.querySelector('.cv-queue'),jump=document.querySelector('.cv-jump button'),port=document.querySelector('.cv-transcript'),content=document.querySelector('.cv-transcript-content'),main=document.querySelector('.ui-shell-main'),button=box(jump),hit=document.elementFromPoint(button.left+button.width/2,button.top+button.height/2);
      return{label,viewport:innerWidth,inert:main.inert,outer:box(outer),composer:box(composer),queue:box(queue),jump:button,content:box(content),scrollTop:port.scrollTop,hittable:jump.contains(hit),horizontal:document.documentElement.scrollWidth-innerWidth,ids:[...document.querySelectorAll('.cv-queue-item')].map(row=>row.dataset.queueId).sort()};
    },label);
    receipt.push(state);await fs.writeFile(path.join(output,'narrow-chat-layout.json'),JSON.stringify(receipt,null,2));
    assert(Math.abs(state.queue.left-state.composer.left)<=1);assert(Math.abs(state.queue.width-state.composer.width)<=1);
    assert(Math.abs(state.content.left-state.composer.left)<=1);assert(Math.abs(state.content.width-state.composer.width)<=1);
    assert(Math.abs(state.jump.left+state.jump.width/2-state.composer.left-state.composer.width/2)<=1);
    assert(state.jump.left>=state.outer.left-1&&state.jump.right<=state.outer.right+1,'the full Jump button stays inside its actual clipping viewport');
    assert(state.horizontal<=1);assert.deepEqual(state.ids,queued.map(row=>row.id).sort());
    if(!state.inert)assert.equal(state.hittable,true);
    return state;
  };
  try {
    await check('Jump and own queued messages retain the chat axis through narrow sidebar overlays and resizing',async()=>{
      target=await api('POST','agents',{title:'UI compact queued layout'});
      await page.locator(`.ui-shell-agent-row[data-agent-id="${target.id}"]`).first().click();
      const sent=await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle sidebar fade history.'});await awaitProcessed(sent.id);
      await until(()=>page.locator('.cv-transcript').innerText(),text=>text.includes('Section-39'),'compact layout long history');
      await api('POST','dispatcher/pause',{});
      queued=[await api('POST',`agents/${target.id}/inbox`,{payload:'First own queued layout draft.'}),await api('POST',`agents/${target.id}/inbox`,{payload:'Second own queued layout draft.'})];
      const expected=queued.map(row=>row.id).sort();await until(queueIds,ids=>JSON.stringify(ids)===JSON.stringify(expected),'two canonical own queue rows');
      await page.evaluate(()=>document.fonts.ready);
      for(const width of [1440,1037,691,390]){
        await page.setViewportSize({width,height:900});await page.waitForTimeout(400);
        const collapse=page.getByRole('button',{name:'Collapse sidebar',exact:true});if(await collapse.isVisible())await collapse.click();await page.waitForTimeout(380);
        const port=page.locator('.cv-transcript'),box=await port.boundingBox();await port.evaluate(node=>node.scrollTop=node.scrollHeight);
        await page.mouse.move(box.x+box.width/2,box.y+box.height/2);await page.mouse.wheel(0,-450);
        await page.getByRole('button',{name:/^Jump to latest/}).waitFor();const before=await capture(width+'-closed');
        await page.getByRole('button',{name:'Expand sidebar',exact:true}).click();await capture(width+'-opening');await page.waitForTimeout(100);await capture(width+'-transition');await page.waitForTimeout(300);
        const open=await capture(width+'-open');assert(Math.abs(open.scrollTop-before.scrollTop)<=1,'sidebar opening preserves reading position');assert.equal(open.inert,width<900);
        await page.screenshot({path:path.join(output,`narrow-chat-${width}-open.png`)});
        await page.getByRole('button',{name:'Collapse sidebar',exact:true}).click();await page.waitForTimeout(380);
        const closed=await capture(width+'-reclosed');assert.equal(closed.inert,false);assert(Math.abs(closed.scrollTop-before.scrollTop)<=1);
        await page.getByRole('button',{name:/^Jump to latest/}).click();
        await until(()=>port.evaluate(node=>node.scrollHeight-node.scrollTop-node.clientHeight),distance=>distance<=4,'Jump reaches latest after the overlay closes');
      }
      const canonical=await api('GET',`agents/${target.id}/inbox`);assert.deepEqual(canonical.map(row=>row.id).sort(),expected,'layout never rewrites the canonical queue');
      for(const row of queued)assert(await page.locator(`.cv-queue-item[data-queue-id="${row.id}"]`).getByRole('button',{name:'Remove',exact:true}).isEnabled());
    });
  } finally {
    if(target?.id)await api('POST',`agents/${target.id}/terminate`);
    if(!dispatcher.paused)await api('POST','dispatcher/resume',{});
    if(viewport)await page.setViewportSize(viewport);
    await page.locator(`.ui-shell-agent-row[data-agent-id="${agent.id}"]`).first().click();
    await fs.writeFile(path.join(output,'narrow-chat-layout.json'),JSON.stringify(receipt,null,2));
  }
}
module.exports={runNarrowChatLayout};
