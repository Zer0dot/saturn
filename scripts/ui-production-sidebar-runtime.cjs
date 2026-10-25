// Same compiled App and disposable backend; browser input drives the real shell.
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');

module.exports.runSidebarParity = async ({page,api,check,until,awaitProcessed,output,
  parentId='ui-sidebar-parent',childId='ui-sidebar-child-0'}) => {
  const proof={};
  const persist=async()=>{if(output)await fs.writeFile(path.join(output,'sidebar-runtime.json'),JSON.stringify(proof,null,2));};
  const parent=()=>page.locator(`.ui-shell-tree-node[data-agent-id="${parentId}"]`).first();
  const line=()=>parent().locator(':scope > .ui-shell-tree-line');
  const row=id=>page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first();
  const toggle=()=>line().locator('.ui-shell-branch-toggle');
  const sidebar=()=>page.locator('.ui-shell-sidebar-scroll');
  const inner=()=>parent().locator(':scope > .ui-shell-branch-body > .ui-shell-branch-inner');
  const transcript=()=>page.locator('.cv-transcript');
  const select=async id=>{
    await row(id).click();
    await until(()=>row(id).getAttribute('aria-current'),value=>value==='page','canonical sidebar selection');
    await until(()=>page.evaluate(()=>location.hash),value=>value===`#saturn/chat/${id}`,'selected-agent route');
  };
  const expanded=async()=>{
    const expand=page.getByRole('button',{name:'Expand sidebar',exact:true});
    if(await expand.count())await expand.click();
    await until(()=>line().isVisible(),Boolean,'parent band visible');
  };
  const originalViewport=page.viewportSize();
  try{
    await page.setViewportSize({width:1440,height:1000});
    await page.emulateMedia({reducedMotion:'no-preference'});
    await check('parent selection fills its band while disclosure remains a separate action',async()=>{
      assert.equal((await api('GET',`agents/${childId}`)).parent_id,parentId,'fixture is a real persisted hierarchy');
      await expanded();
      if(await toggle().getAttribute('aria-expanded')!=='true')await toggle().click();
      await select(childId);
      const band=await line().boundingBox(),button=await row(parentId).boundingBox(),disclosure=await toggle().boundingBox();
      const before=await toggle().getAttribute('aria-expanded');
      assert(Math.abs(button.x-band.x)<1.5);
      assert(Math.abs(button.x+button.width-disclosure.x)<2,'no dead selection gap before separate disclosure');
      assert(Math.abs(disclosure.x+disclosure.width-band.x-band.width)<2,'disclosure finishes parent band');
      const hit=await page.evaluate(({x,y})=>document.elementFromPoint(x,y)?.closest('button')?.dataset.agentId,
        {x:button.x+button.width-6,y:button.y+button.height/2});
      assert.equal(hit,parentId,'far-right selection-band padding is the actual parent button');
      await page.mouse.click(button.x+button.width-6,button.y+button.height/2);
      await until(()=>row(parentId).getAttribute('aria-current'),value=>value==='page','band selects parent');
      assert.equal(await toggle().getAttribute('aria-expanded'),before,'selection does not collapse');
      await select(childId);
      const route=await page.evaluate(()=>location.hash);
      await toggle().click();
      assert.equal(await toggle().getAttribute('aria-expanded'),'false');
      assert.equal(await page.evaluate(()=>location.hash),route,'disclosure does not select parent');
      await toggle().focus();await page.keyboard.press('Space');
      assert.equal(await toggle().getAttribute('aria-expanded'),'true');
      await row(parentId).focus();await page.keyboard.press('Enter');
      await until(()=>row(parentId).getAttribute('aria-current'),value=>value==='page','keyboard parent selection');
      proof.selection={band,button,disclosure,hit,separateDisclosure:true};await persist();
    });
    await check('spawned-agent scrolling chains to the sidebar at both boundaries',async()=>{
      await expanded();if(await toggle().getAttribute('aria-expanded')!=='true')await toggle().click();
      await sidebar().evaluate(element=>{element.scrollTop=0;});
      await inner().evaluate(element=>{element.scrollTop=0;});
      const dimensions=await inner().evaluate(element=>({height:element.clientHeight,max:element.scrollHeight-element.clientHeight,
        policy:getComputedStyle(element).overscrollBehaviorY}));
      const outerMax=await sidebar().evaluate(element=>element.scrollHeight-element.clientHeight);
      assert(dimensions.max>50 && outerMax>50,'fixture overflows both real scroll regions');assert.equal(dimensions.policy,'auto');
      const box=await inner().boundingBox();await page.mouse.move(box.x+box.width/2,box.y+Math.min(50,box.height/2));
      await page.mouse.wheel(0,80);
      await until(()=>inner().evaluate(element=>element.scrollTop),value=>value>0,'child list scrolls normally');
      assert.equal(await sidebar().evaluate(element=>element.scrollTop),0,'inner wheel first consumes child space');
      await inner().evaluate(element=>{element.scrollTop=element.scrollHeight;});
      await page.mouse.wheel(0,180);
      await until(()=>sidebar().evaluate(element=>element.scrollTop),value=>value>0,'wheel chains down at child boundary');
      const down=await sidebar().evaluate(element=>element.scrollTop);
      await sidebar().evaluate(element=>{element.scrollTop=30;});
      await inner().evaluate(element=>{element.scrollTop=0;});
      const topBox=await inner().boundingBox();await page.mouse.move(topBox.x+topBox.width/2,Math.max(topBox.y+8,70));
      const before=await sidebar().evaluate(element=>element.scrollTop);assert(before>0);
      await page.mouse.wheel(0,-100);
      await until(()=>sidebar().evaluate(element=>element.scrollTop),value=>value<before,'wheel chains up at child boundary');
      proof.scroll={...dimensions,outerMax,down,up:await sidebar().evaluate(element=>element.scrollTop)};await persist();
    });
    await check('execution orbit fades visually while Idle status is immediate and reduced-motion skips the fade',async()=>{
      await sidebar().evaluate(element=>{element.scrollTop=0;});await select(parentId);
      await page.evaluate(id=>{
        const button=document.querySelector(`.ui-shell-agent-row[data-agent-id="${id}"]`);
        const avatar=button.querySelector('.ui-shell-avatar'),orbits=[...avatar.querySelectorAll('.ui-shell-exec-orbit')];
        const state=window.sidebarFade={running:true,samples:[]};
        const sample=()=>{
          if(!state.running)return;
          state.samples.push({at:performance.now(),status:button.getAttribute('aria-label'),class:avatar.className,
            opacity:Number(getComputedStyle(orbits[0]).opacity),sameNodes:orbits.every(node=>node.isConnected && avatar.contains(node))});
          requestAnimationFrame(sample);
        };sample();
      },parentId);
      try{
        const sent=await api('POST',`agents/${parentId}/priority`,{payload:'UI lifecycle sidebar fade history.'});
        await until(()=>row(parentId).getAttribute('aria-label'),label=>label.includes('Working'),'real executing state');
        await until(()=>row(parentId).locator('.ui-shell-exec-orbit').first().evaluate(element=>Number(getComputedStyle(element).opacity)),value=>value>0.99,'working orbit visible');
        await awaitProcessed(sent.id);
        await until(()=>row(parentId).getAttribute('aria-label'),label=>label.includes('Idle'),'real idle state');
        await until(()=>row(parentId).locator('.ui-shell-exec-orbit').first().evaluate(element=>Number(getComputedStyle(element).opacity)),value=>value===0,'visual orbit exit settled');
        const samples=await page.evaluate(()=>window.sidebarFade.samples);
        assert(samples.every(sample=>sample.sameNodes),'idle transition retains the same two SVG nodes');
        assert(samples.some(sample=>sample.status.includes('Idle') && sample.opacity>0 && sample.opacity<1),'accurate Idle label precedes visual opacity settling');
        await page.emulateMedia({reducedMotion:'reduce'});
        const reduced=await row(parentId).locator('.ui-shell-exec-orbit').first().evaluate(element=>({opacity:getComputedStyle(element).opacity,
          transition:getComputedStyle(element).transitionDuration,animation:getComputedStyle(element).animationName}));
        assert.equal(Number(reduced.opacity),0);assert(reduced.transition.split(',').every(value=>parseFloat(value)===0));assert.equal(reduced.animation,'none');
        proof.fade={samples,reduced,messageId:sent.id};await persist();
      }finally{await page.evaluate(()=>{if(window.sidebarFade)window.sidebarFade.running=false;});await page.emulateMedia({reducedMotion:'no-preference'});}
    });
    await check('history scrollbar stays at the main-pane edge while message content aligns with the composer',async()=>{
      await select(parentId);await until(()=>transcript().innerText(),text=>text.includes('Section-39'),'real long history');
      const layouts=[];
      const capture=async label=>{
        await page.waitForTimeout(380);
        const geometry=await page.evaluate(()=>{
          const rect=element=>{const r=element.getBoundingClientRect();return {left:r.left,right:r.right,width:r.width};};
          const query=selector=>document.querySelector(selector);
          const port=query('.cv-transcript'),slot=query('.ui-shell-conversation'),drawer=query('.ui-shell-loadout:not([hidden])');
          return {main:rect(query('.ui-shell-main')),port:rect(port),content:rect(query('.cv-transcript-content')),composer:rect(query('.ui-shell-composer')),
            drawer:drawer?rect(drawer):null,portOverflow:getComputedStyle(port).overflowY,slotOverflow:getComputedStyle(slot).overflowY,
            max:port.scrollHeight-port.clientHeight,horizontal:port.scrollWidth-port.clientWidth};
        });
        const right=geometry.drawer?.left ?? geometry.main.right;
        assert(Math.abs(geometry.port.right-right)<2,'scrollbar belongs to full available chat pane');
        assert(Math.abs(geometry.content.left-geometry.composer.left)<2,'inner content shares composer axis');
        assert(Math.abs(geometry.content.width-geometry.composer.width)<2,'inner content keeps centered column width');
        assert.equal(geometry.slotOverflow,'hidden');assert.equal(geometry.portOverflow,'auto');assert(geometry.horizontal<2);
        layouts.push({label,size:page.viewportSize(),...geometry});
      };
      for(const size of [{width:1440,height:1000},{width:960,height:720},{width:460,height:820},{width:390,height:844}]){
        await page.setViewportSize(size);
        const collapse=page.getByRole('button',{name:'Collapse sidebar',exact:true});
        if(size.width<900 && await collapse.count())await collapse.click();
        await until(()=>transcript().evaluate(element=>element.clientWidth),value=>value>100,'responsive transcript width');
        await capture('viewport');
        if(size.width===1440){
          const resize=page.getByRole('separator',{name:'Resize sidebar',exact:true});
          await resize.focus();await page.keyboard.press('ArrowRight');await page.keyboard.press('ArrowRight');
          try{await capture('resized-sidebar');}finally{await resize.focus();await page.keyboard.press('ArrowLeft');await page.keyboard.press('ArrowLeft');}
          await collapse.click();await capture('desktop-rail');
          await page.getByRole('button',{name:'Expand sidebar',exact:true}).click();
          await page.getByRole('button',{name:'Open Loadout',exact:true}).click();
          const drawer=page.locator('.ui-shell-loadout');await drawer.waitFor({state:'visible'});
          try{await capture('wide-loadout');}finally{await drawer.getByRole('button',{name:'Close Loadout',exact:true}).click();}
        }
      }
      proof.layouts=layouts;await persist();
    });
  }finally{
    if(originalViewport)await page.setViewportSize(originalViewport);
    await page.emulateMedia({reducedMotion:'no-preference'});
    await persist();
  }
};
