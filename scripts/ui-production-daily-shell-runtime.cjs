const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const path=require('node:path');
const crypto=require('node:crypto');

async function runDailyShell({page,context,api,check,until,agent,output}) {
  assert.equal(new URL(page.url()).hostname,'127.0.0.1','disposable runtime only');
  const viewport=page.viewportSize(),original=await api('GET','me');
  const sidebarCollapsed=await page.getByRole('button',{name:'Expand sidebar',exact:true}).count()>0;
  const reduced=await page.evaluate(()=>matchMedia('(prefers-reduced-motion: reduce)').matches);
  const key=`saturn_ui_favorites:${original.id}`;
  const saved=await page.evaluate(key=>localStorage.getItem(key),key);
  const sidebar=await page.evaluate(()=>localStorage.getItem('saturn_ui_sidebar_collapsed'));
  const receipt={user:original.id,keyboard:[],favorites:[],layouts:[],motion:[]},created=[];
  const input=()=>page.locator('.cv-composer-text');
  const row=id=>page.locator(`.ui-shell-tree .ui-shell-agent-row[data-agent-id="${id}"]`);
  const favorite=id=>page.locator(`.ui-shell-favorite-row[data-agent-id="${id}"]`);
  const expand=async()=>{const button=page.getByRole('button',{name:'Expand sidebar',exact:true});if(await button.count())await button.click();};
  const select=async target=>{await expand();await row(target.id).click();await until(()=>input().getAttribute('data-composer-owner'),owner=>owner?.endsWith(':'+target.id),'daily shell target ready');};
  const setFavorite=async(target,wanted)=>{
    await expand();await row(target.id).click({button:'right'});
    const menu=page.getByRole('menu');await menu.waitFor();
    await menu.getByRole('menuitem',{name:wanted?'Favorite':'Remove favorite',exact:true}).click();
    await until(()=>favorite(target.id).count(),count=>count===(wanted?1:0),'favorite action committed');
  };
  const reload=async()=>{await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await expand();};
  try {
    await page.setViewportSize({width:1440,height:1000});
    await page.evaluate(key=>localStorage.setItem(key,'[]'),key);await reload();
    for(let i=0;i<8;i++)created.push(await api('POST','agents',{title:`UI daily shell ${i}`}));
    const a=created[0],b=created[1];
    await check('daily shell launcher shows canonical uploaded avatars and fallback while Ctrl E works from chat',async()=>{
      const png=Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aXioAAAAASUVORK5CYII=','base64');
      const origin=new URL(page.url()).origin;
      const upload=await context.request.post(origin+'/api/v1/files',{headers:{Origin:origin},multipart:{file:{name:'daily-launcher.png',mimeType:'image/png',buffer:png}}});
      assert(upload.ok(),`upload fixture: ${upload.status()}`);const file=await upload.json();
      await api('PUT',`agents/${a.id}`,{avatar_path:file.path});await reload();await select(a);
      await input().fill('Daily shell composer draft');await input().focus();
      await input().evaluate(node=>node.dispatchEvent(new KeyboardEvent('keydown',{key:'e',ctrlKey:true,isComposing:true,bubbles:true,cancelable:true})));
      assert.equal(await page.locator('.ui-shell-launcher').count(),0,'IME never opens launcher');
      await input().evaluate(node=>node.dispatchEvent(new KeyboardEvent('keydown',{key:'e',ctrlKey:true,repeat:true,bubbles:true,cancelable:true})));
      assert.equal(await page.locator('.ui-shell-launcher').count(),0,'repeat never opens launcher');
      await page.keyboard.press('Control+e');const palette=page.locator('.ui-shell-launcher');await palette.waitFor();
      const search=palette.getByRole('combobox',{name:'Find agent',exact:true});await search.fill(a.title);
      const result=palette.getByRole('option');assert.equal(await result.count(),1);assert((await result.getAttribute('id')).endsWith(a.id));
      const image=result.locator('.ui-shell-avatar-image');await image.waitFor();
      await until(()=>image.evaluate(node=>node.complete&&node.naturalWidth>0),Boolean,'launcher uploaded photo decoded');
      assert.equal(new URL(await image.getAttribute('src'),page.url()).pathname,'/api/v1/files/'+file.path.split('/').at(-1));
      await search.fill(b.title);assert.equal(await palette.getByRole('option').locator('.ui-shell-avatar-image').count(),0);
      assert((await palette.getByRole('option').locator('.ui-shell-avatar-glyph').textContent()).trim());
      await page.keyboard.press('Escape');await palette.waitFor({state:'detached'});assert.equal(await input().inputValue(),'Daily shell composer draft');
      await page.getByRole('button',{name:'Open Settings',exact:true}).click();const settings=page.locator('#settings-lane-dialog');await settings.waitFor();
      const name=page.locator('#production-display-name');await settings.getByRole('button',{name:'Account',exact:true}).click();await name.focus();await page.keyboard.press('Control+e');
      assert.equal(await page.locator('.ui-shell-launcher').count(),0,'native dialog editable keeps its shortcut');await page.keyboard.press('Escape');await settings.waitFor({state:'detached'});
      receipt.keyboard.push({composerCtrlE:true,imeIgnored:true,repeatIgnored:true,dialogIgnored:true,canonicalAvatar:file.path});
    });
    await check('daily shell Escape returns to new chat from focused composer and real noninput focus after overlays dismiss',async()=>{
      await select(a);await input().focus();await page.keyboard.press('Control+e');await page.locator('.ui-shell-launcher').waitFor();await page.keyboard.press('Escape');
      await page.locator('.ui-shell-launcher').waitFor({state:'detached'});assert.equal(await page.locator('.ui-shell').getAttribute('data-phase'),'chat','launcher Escape does not navigate');
      await row(a.id).click({button:'right'});await page.getByRole('menu').waitFor();await page.keyboard.press('Escape');await page.getByRole('menu').waitFor({state:'detached'});
      assert.equal(await page.locator('.ui-shell').getAttribute('data-phase'),'chat','context menu Escape does not navigate');
      await page.getByRole('button',{name:'Open Loadout',exact:true}).click();const drawer=page.locator('.ui-shell-loadout');
      await until(()=>drawer.getAttribute('data-open'),open=>open==='true','Loadout opened');await drawer.getByRole('button',{name:'Close Loadout',exact:true}).focus();await page.keyboard.press('Escape');
      await until(()=>drawer.getAttribute('data-open'),open=>open==='false','Loadout Escape closes drawer');assert.equal(await page.locator('.ui-shell').getAttribute('data-phase'),'chat');
      await page.setViewportSize({width:390,height:650});await expand();await row(a.id).focus();await page.keyboard.press('Escape');await page.getByRole('button',{name:'Expand sidebar',exact:true}).waitFor();
      assert.equal(await page.locator('.ui-shell').getAttribute('data-phase'),'chat','compact sidebar Escape does not navigate');await page.setViewportSize({width:1440,height:1000});await expand();
      for(const focus of ['composer','sidebar','header','body']){
        await select(a);const target=focus==='composer'?input():focus==='sidebar'?row(a.id):focus==='header'?page.getByRole('button',{name:'Open Loadout',exact:true}):page.locator('body');
        if(focus==='body')await target.evaluate(node=>node.setAttribute('tabindex','-1'));
        await target.focus();assert(await target.evaluate(node=>node===document.activeElement));
        await target.evaluate(node=>node.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',isComposing:true,bubbles:true,cancelable:true})));
        assert.equal(await page.locator('.ui-shell').getAttribute('data-phase'),'chat','composing Escape does not navigate');
        await page.keyboard.press('Escape');await until(()=>page.locator('.ui-shell').getAttribute('data-phase'),phase=>phase==='start',focus+' Escape new chat');
        receipt.keyboard.push({escapeFrom:focus,newChat:true});
      }
      await select(a);assert.equal(await input().inputValue(),'Daily shell composer draft','navigation preserves agent draft');
    });
    await check('daily shell favorites survive both favorite and unfavorite refresh without initialization writes',async()=>{
      await setFavorite(a,true);await reload();await until(()=>favorite(a.id).count(),count=>count===1,'favorite survives reload');
      const single=await page.locator('.ui-shell-favorites-list').boundingBox();assert(single&&Math.abs(single.height-46)<=1,'a single favorite uses natural row height');
      const stored=await page.evaluate(key=>JSON.parse(localStorage.getItem(key)),key);assert(stored.includes(a.id));receipt.favorites.push({state:'favorite',stored});
      await setFavorite(a,false);await reload();await until(()=>row(a.id).count(),count=>count===1,'canonical graph loaded after unfavorite');assert.equal(await favorite(a.id).count(),0);
      const removed=await page.evaluate(key=>JSON.parse(localStorage.getItem(key)),key);assert(!removed.includes(a.id));receipt.favorites.push({state:'unfavorite',stored:removed});
    });
    await check('daily shell Favorites grow with available height to the approved cap and retain scroll, rows and agent access',async()=>{
      for(const target of created)await setFavorite(target,true);
      const graph=await api('GET','graph'),stored=new Set(await page.evaluate(key=>JSON.parse(localStorage.getItem(key)),key));
      const expectedFavorites=graph.nodes.filter(node=>node.status!=='terminated'&&!node.ephemeral_parent_id&&stored.has(node.id)).length;
      for(const [width,height]of [[1440,500],[1440,1000],[390,650]]){
        await page.setViewportSize({width,height});await expand();
        const list=page.locator('.ui-shell-favorites-list');await list.waitFor();await list.evaluate(node=>{node.scrollTop=0;});
        const boundary=page.locator('.ui-shell-favorites-scroll-frame');await until(()=>boundary.getAttribute('data-fade-bottom'),value=>value==='true','Favorites bottom overflow fade');
        const pose=await list.evaluate(node=>{const r=node.getBoundingClientRect(),s=node.closest('.ui-shell-sidebar').getBoundingClientRect();return{height:r.height,max:parseFloat(getComputedStyle(node).maxHeight),content:node.scrollHeight,rows:node.querySelectorAll('.ui-shell-favorite-row').length,sidebarHeight:s.height,scrollable:node.scrollHeight>node.clientHeight,horizontal:document.documentElement.scrollWidth-innerWidth};});
        assert(pose.height<=pose.max+1);assert(pose.scrollable);assert.equal(pose.rows,expectedFavorites);assert(pose.horizontal<=1);
        const expected=Math.min(.4*pose.sidebarHeight,260);assert(Math.abs(pose.max-expected)<=1,'approved viewport-responsive cap');
        await list.evaluate(node=>{node.scrollTop=node.scrollHeight;});await until(()=>list.evaluate(node=>node.scrollTop),n=>n>0,'Favorites remains independently scrollable');
        await until(()=>boundary.getAttribute('data-fade-top'),value=>value==='true','Favorites top overflow fade');assert.equal(await boundary.getAttribute('data-fade-bottom'),'false');
        const treeRow=page.locator('.ui-shell-tree .ui-shell-agent-row').first();await treeRow.scrollIntoViewIfNeeded();
        const agentAccess=await treeRow.evaluate(node=>{const r=node.getBoundingClientRect();return document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)?.closest('.ui-shell-agent-row')===node;});assert(agentAccess,'Agents remains reachable below Favorites');
        receipt.layouts.push({width,height,...pose,agentAccess});
      }
      assert(receipt.layouts[0].height<receipt.layouts[1].height,'Favorites grows beyond small layout');await page.screenshot({path:path.join(output,'daily-shell-favorites-narrow.png')});
    });
    await check('daily shell new-chat Saturn visibly animates the approved asset and uses a static reduced-motion fallback',async()=>{
      await page.setViewportSize({width:1440,height:1000});await page.getByRole('button',{name:'New chat',exact:true}).click();await until(()=>page.locator('.ui-shell').getAttribute('data-phase'),x=>x==='start','new chat background scene');
      await page.emulateMedia({reducedMotion:'no-preference'});const motion=page.locator('.ui-shell-planet-motion');await until(()=>motion.evaluate(node=>node.complete&&node.naturalWidth>0&&getComputedStyle(node).display!=='none'),Boolean,'animated asset loaded');
      const response=await context.request.get(new URL(await motion.getAttribute('src'),page.url()).href);assert(response.ok());const bytes=await response.body();
      assert.equal(crypto.createHash('sha256').update(bytes).digest('hex'),'a62759f89d85d3c2b6bf341f091d263b9f3a591483b86ab67edfad495aa2e4a6');
      let frames=0,duration=0;for(let at=12;at+8<=bytes.length;){const size=bytes.readUInt32LE(at+4);if(bytes.toString('ascii',at,at+4)==='ANMF'){frames++;duration+=bytes.readUIntLE(at+20,3);}at+=8+size+(size%2);}assert.equal(frames,120);assert.equal(duration,36000);
      await page.waitForTimeout(2100);const hashes=[];
      for(let i=0;i<3;i++){const image=await page.screenshot({clip:{x:310,y:650,width:700,height:300}});hashes.push(crypto.createHash('sha256').update(image).digest('hex'));await fs.writeFile(path.join(output,`daily-shell-planet-${i}.png`),image);await page.waitForTimeout(900);}
      assert.equal(new Set(hashes).size,3,'planet-only pixels change after entrance fade');
      await page.emulateMedia({reducedMotion:'reduce'});const still=page.locator('.ui-shell-planet-still');await until(()=>still.evaluate(node=>node.complete&&getComputedStyle(node).display!=='none'),Boolean,'reduced motion static planet');assert.equal(await motion.isVisible(),false);
      const reduced=[];for(let i=0;i<2;i++){reduced.push(crypto.createHash('sha256').update(await page.screenshot({clip:{x:310,y:650,width:700,height:300}})).digest('hex'));await page.waitForTimeout(900);}assert.equal(reduced[0],reduced[1]);
      receipt.motion.push({frames,duration,normal:hashes,reduced});await page.emulateMedia({reducedMotion:'no-preference'});
    });
  } finally {
    const cleanup=[];
    const restore=async(label,action)=>{try{await action();}catch(error){cleanup.push({label,error:error.message});}};
    await restore('favorites',()=>page.evaluate(([key,saved])=>{if(saved===null)localStorage.removeItem(key);else localStorage.setItem(key,saved);},[key,saved]));
    for(const target of created)await restore('terminate '+target.id,()=>api('POST',`agents/${target.id}/terminate`));
    await restore('viewport',async()=>{if(viewport)await page.setViewportSize(viewport);});
    await restore('motion',()=>page.emulateMedia({reducedMotion:reduced?'reduce':'no-preference'}));
    await restore('current agent',async()=>{await reload();await select(agent);});
    await restore('sidebar',async()=>{
      const toggle=page.getByRole('button',{name:sidebarCollapsed?'Collapse sidebar':'Expand sidebar',exact:true});if(await toggle.count())await toggle.click();
      await page.evaluate(sidebar=>{if(sidebar===null)localStorage.removeItem('saturn_ui_sidebar_collapsed');else localStorage.setItem('saturn_ui_sidebar_collapsed',sidebar);},sidebar);
    });
    receipt.cleanup=cleanup;
    await fs.writeFile(path.join(output,'daily-shell.json'),JSON.stringify(receipt,null,2));
    await check('daily shell restores its disposable agents preferences viewport and current agent',async()=>assert.deepEqual(cleanup,[]));
  }
}
module.exports={runDailyShell};
