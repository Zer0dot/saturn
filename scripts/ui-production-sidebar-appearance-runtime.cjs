const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');

async function runSidebarAppearance({page,api,check,until,output,awaitProcessed}) {
  const role='A deliberately long sidebar role that must fade without losing its identity';
  const id='ui-sidebar-parent', long='A deliberately long agent name that must fade beside its count';
  const row=()=>page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first();
  const name=()=>row().locator('.ui-shell-agent-name');
  const receipt={edges:[],names:[],ring:[]};
  const persist=()=>fs.writeFile(path.join(output,'sidebar-appearance.json'),JSON.stringify(receipt,null,2));
  const original=await api('GET',`agents/${id}`),viewport=page.viewportSize();
  const metadata=async fields=>{
    await api('PUT',`agents/${id}`,fields);const saved=await api('GET',`agents/${id}`);
    for(const [key,value] of Object.entries(fields))assert.deepEqual(saved[key],value);
    // Direct fixture preparation does not publish graph metadata events.
    await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await row().click();
    await until(()=>page.locator('.cv-transcript').getAttribute('id'),value=>value===`production-history-${id}`,'canonical metadata loaded');
  };
  const favoriteIds=Array.from({length:8},(_,i)=>'ui-sidebar-root-'+i);
  const favorite=async(target,enabled)=>{
    await page.locator(`.ui-shell-agent-row[data-agent-id="${target}"]`).first().click({button:'right'});
    const menu=page.getByRole('menu');await menu.waitFor();
    const desired=menu.getByRole('menuitem',{name:enabled?'Favorite':'Remove favorite',exact:true});
    if(await desired.count())await desired.click();else await page.keyboard.press('Escape');
  };
  const edge=async(locator,position,label)=>{
    const viewport=locator.locator(':scope > div').first();
    await viewport.evaluate((node,position)=>{node.scrollTop=position==='end'?node.scrollHeight:position==='middle'?(node.scrollHeight-node.clientHeight)/2:0;},position);
    const expected=await viewport.evaluate(node=>({top:node.scrollTop>.5,bottom:node.scrollTop+node.clientHeight<node.scrollHeight-.5,overflow:node.scrollHeight>node.clientHeight+.5}));
    await until(()=>locator.evaluate(node=>({top:node.dataset.fadeTop==='true',bottom:node.dataset.fadeBottom==='true'})),state=>state.top===(expected.top&&expected.overflow)&&state.bottom===(expected.bottom&&expected.overflow),label+' actual edges');
    const state=await locator.evaluate(node=>{const top=getComputedStyle(node,'::before'),bottom=getComputedStyle(node,'::after');return{top:node.dataset.fadeTop,bottom:node.dataset.fadeBottom,topOpacity:top.opacity,bottomOpacity:bottom.opacity,pointerTop:top.pointerEvents,pointerBottom:bottom.pointerEvents,background:bottom.backgroundImage,mask:bottom.maskImage};});
    assert.equal(state.pointerTop,'none');assert.equal(state.pointerBottom,'none');
    assert.equal(Number(state.topOpacity),expected.top&&expected.overflow?1:0);assert.equal(Number(state.bottomOpacity),expected.bottom&&expected.overflow?1:0);
    receipt.edges.push({label,position,expected,state});await persist();
  };
  try {
    await page.setViewportSize({width:1440,height:1000});
    const expand=page.getByRole('button',{name:'Expand sidebar',exact:true});if(await expand.count())await expand.click();
    await check('long sidebar names fade only while clipped and preserve accessible identity and controls',async()=>{
      await metadata({title:long,role});
      await until(()=>name().getAttribute('data-overflow'),value=>value==='true','long name measured');
      const state=await row().evaluate(node=>{const name=node.querySelector('.ui-shell-agent-name');return{label:node.getAttribute('aria-label'),full:name.textContent,mask:getComputedStyle(name).maskImage,width:name.clientWidth,content:name.firstElementChild.getBoundingClientRect().width,count:node.querySelector('.ui-shell-agent-spawn-count')?.textContent};});
      assert(state.label.includes(long));assert.equal(state.full,long);assert.notEqual(state.mask,'none');assert(state.content>state.width);
      await row().click();assert.equal(await page.locator('.cv-transcript').getAttribute('id'),`production-history-${id}`);
      const toggle=page.locator(`.ui-shell-tree-node[data-agent-id="${id}"] > .ui-shell-tree-line .ui-shell-branch-toggle`);assert(await toggle.isEnabled());assert.match(await toggle.textContent(),/18/);
      const badge=row().locator('.ui-shell-agent-text > span.ui-shell-fading-label');
      assert.equal(await badge.textContent(),role);assert.equal(await badge.evaluate(node=>getComputedStyle(node).display),'none','canonical tree keeps secondary role hidden');
      const resize=page.getByRole('separator',{name:'Resize sidebar',exact:true});
      for(const [label,viewport,width] of [['expanded',{width:1440,height:1000},280],['constrained',{width:1440,height:1000},260],['narrow-expanded',{width:390,height:844},280]]){
        await page.setViewportSize({width:1440,height:1000});const expand=page.getByRole('button',{name:'Expand sidebar',exact:true});if(await expand.count())await expand.click();
        const box=await resize.boundingBox();await page.mouse.move(box.x+box.width/2,box.y+box.height/2);await page.mouse.down();await page.mouse.move(width,box.y+box.height/2);await page.mouse.up();
        await page.setViewportSize(viewport);const narrowExpand=page.getByRole('button',{name:'Expand sidebar',exact:true});if(await narrowExpand.count())await narrowExpand.click();
        await until(()=>name().getAttribute('data-overflow'),value=>value==='true',label+' joint overflow');
        const joint=await row().evaluate(node=>{const name=node.querySelector('.ui-shell-agent-name'),role=node.querySelector('.ui-shell-agent-text > span');return{label:node.getAttribute('aria-label'),name:{width:name.getBoundingClientRect().width,full:name.textContent,fade:name.dataset.overflow},role:{width:role.getBoundingClientRect().width,full:role.textContent,display:getComputedStyle(role).display}};});
        assert(joint.name.width>0,'primary name remains visible');assert.equal(joint.role.width,0);assert.equal(joint.role.display,'none');assert.equal(joint.name.full,long);assert.equal(joint.role.full,role);assert(joint.label.includes(long));assert.equal(joint.name.fade,'true');receipt.names.push({pose:label,...joint});
      }
      await page.setViewportSize({width:1440,height:1000});const reset=await resize.boundingBox();await page.mouse.move(reset.x+reset.width/2,reset.y+reset.height/2);await page.mouse.down();await page.mouse.move(280,reset.y+reset.height/2);await page.mouse.up();
      receipt.names.push(state);await page.screenshot({path:path.join(output,'sidebar-long-name.png')});
      await metadata({title:'Short',role:'Short'});await until(()=>name().getAttribute('data-overflow'),value=>value==='false','short name clears mask');
      assert.equal(await name().evaluate(node=>getComputedStyle(node).maskImage),'none');assert.equal(await row().locator('.ui-shell-agent-text > span.ui-shell-fading-label').getAttribute('data-overflow'),'false');
      await metadata({title:long,role});await until(()=>name().getAttribute('data-overflow'),value=>value==='true','rename remeasured');await persist();
    });
    await check('sidebar, Favorites and spawned lists fade only their actually clipped top and bottom edges',async()=>{
      for(const target of favoriteIds)await favorite(target,true);
      await favorite(id,true);const favoriteRole=page.locator(`.ui-shell-favorite-row[data-agent-id="${id}"] .ui-shell-favorite-role`);
      await until(()=>favoriteRole.getAttribute('data-overflow'),value=>value==='true','long favorite role measured');assert.equal(await favoriteRole.textContent(),role);
      await favorite(id,false);
      const favorites=page.locator('.ui-shell-favorites-scroll-frame'),whole=page.locator('.ui-shell-sidebar-scroll-frame');
      const branch=page.locator(`.ui-shell-tree-node[data-agent-id="${id}"] > .ui-shell-branch-body`);
      const toggle=page.locator(`.ui-shell-tree-node[data-agent-id="${id}"] > .ui-shell-tree-line .ui-shell-branch-toggle`);if(await toggle.getAttribute('aria-expanded')!=='true')await toggle.click();
      for(const [label,locator] of [['whole',whole],['favorites',favorites],['spawned',branch]])for(const position of ['start','middle','end'])await edge(locator,position,label);
      for(const target of favoriteIds.slice(1))await favorite(target,false);
      await edge(favorites,'start','favorites-no-overflow');
      assert.equal(await favorites.getAttribute('data-fade-bottom'),'false');
      for(const target of favoriteIds.slice(1))await favorite(target,true);
      for(const [label,size,scheme,motion] of [['desktop',{width:1440,height:1000},'dark','no-preference'],['rail',{width:390,height:844},'dark','no-preference'],['light-reduced',{width:390,height:844},'light','reduce']]){
        await page.setViewportSize(size);await page.emulateMedia({colorScheme:scheme,reducedMotion:motion});
        await edge(whole,'middle',label+'-whole');await edge(favorites,'middle',label+'-favorites');
        await page.screenshot({path:path.join(output,`sidebar-fades-${label}.png`)});
      }
    });
    await check('Needs you preserves and fades long request details without masking its count or action',async()=>{
      await page.setViewportSize({width:1440,height:1000});await row().click();
      await until(()=>page.locator('.cv-transcript').getAttribute('id'),value=>value===`production-history-${id}`,'request proof targets the parent conversation after favorite actions');
      const sent=await api('POST',`agents/${id}/priority`,{payload:'UI lifecycle sidebar request details.'});await awaitProcessed(sent.id);
      const request=page.locator('.cv-request').filter({hasText:'A deliberately long human request preview'});await request.waitFor();
      const sidebarRequest=page.locator('.ui-shell-request-row').filter({hasText:long});
      const preview=sidebarRequest.locator('.ui-shell-request-text > span.ui-shell-fading-label');
      await until(()=>preview.getAttribute('data-overflow'),value=>value==='true','long safe preview measured');
      assert((await preview.textContent()).includes('A deliberately long human request preview'));assert.notEqual(await preview.evaluate(node=>getComputedStyle(node).maskImage),'none');
      assert.equal(await sidebarRequest.locator('.ui-shell-count').textContent(),'1');await sidebarRequest.click();
      await page.screenshot({path:path.join(output,'sidebar-request-detail-fade.png')});
      await request.getByRole('textbox').fill('UI lifecycle sidebar request answered.');await request.getByRole('button',{name:'Submit answer',exact:true}).click();await request.waitFor({state:'detached'});
    });
    await check('a saved photo has a visible foreground status ring with working motion and paused exit fade',async()=>{
      await page.setViewportSize({width:1440,height:1000});await page.emulateMedia({reducedMotion:'no-preference'});
      const png=Buffer.from(await page.evaluate(()=>{const canvas=document.createElement('canvas');canvas.width=64;canvas.height=64;const c=canvas.getContext('2d');c.fillStyle='#345abc';c.fillRect(0,0,64,64);return canvas.toDataURL().split(',')[1];}),'base64');
      const response=await page.request.post(new URL('/api/v1/files',page.url()).href,{headers:{Origin:new URL(page.url()).origin},multipart:{file:{name:'ring.png',mimeType:'image/png',buffer:png}}});assert(response.ok());const file=await response.json();
      await metadata({avatar_path:file.path});
      await until(()=>row().locator('img').evaluate(image=>image.complete&&image.naturalWidth>0),Boolean,'real stored image loads');
      const sent=await api('POST',`agents/${id}/priority`,{payload:'UI lifecycle sidebar fade history.'});
      await until(()=>row().locator('.ui-shell-avatar').getAttribute('class'),value=>value.includes('ui-shell-avatar-working'),'actual working state');
      const sample=()=>row().locator('.ui-shell-avatar').evaluate(node=>{const image=node.querySelector('img'),front=node.querySelector('.ui-shell-orbit-front'),style=getComputedStyle(front),bounds=node.getBoundingClientRect(),orbit=front.getBoundingClientRect();return{className:node.className,imageZ:getComputedStyle(image).zIndex,frontZ:style.zIndex,opacity:style.opacity,animation:style.animationPlayState,bounds:{width:bounds.width,height:bounds.height},orbit:{width:orbit.width,height:orbit.height},duration:style.transitionDuration};});
      const working=await sample();assert(Number(working.frontZ)>Number(working.imageZ));assert(working.orbit.width>working.bounds.width);assert(working.orbit.height>working.bounds.height);assert.equal(working.animation,'running');
      receipt.ring.push({phase:'working',...working});await page.screenshot({path:path.join(output,'sidebar-photo-working-ring.png')});
      await awaitProcessed(sent.id);
      await until(()=>row().locator('.ui-shell-avatar').getAttribute('class'),value=>!value.includes('ui-shell-avatar-working'),'canonical nonworking status');
      const paused=await sample();assert.equal(paused.animation,'paused');assert.equal(paused.duration,'0.28s');receipt.ring.push({phase:'nonworking',...paused});
      await until(()=>sample(),value=>Number(value.opacity)===0,'280ms ring exit completes');
      await page.emulateMedia({reducedMotion:'reduce'});assert.equal(await row().locator('.ui-shell-orbit-front').evaluate(node=>getComputedStyle(node).animationName),'none');
      await persist();
    });
  } finally {
    for(const target of favoriteIds)await favorite(target,false);
    await api('PUT',`agents/${id}`,{title:original.title,role:original.role,avatar_path:original.avatar_path,avatar_source_path:original.avatar_source_path,avatar_transform:original.avatar_transform});
    if(viewport)await page.setViewportSize(viewport);await page.emulateMedia({colorScheme:'dark',reducedMotion:'no-preference'});await persist();
  }
}
module.exports={runSidebarAppearance};
