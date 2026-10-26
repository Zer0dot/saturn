const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const {withResponse}=require('./ui-observe-response.cjs');

module.exports.runSelectionFocus=async({page,api,check,until,agent,output})=>{
  assert.equal(new URL(page.url()).hostname,'127.0.0.1');
  const viewport=page.viewportSize(),key='saturn_ui_sidebar_collapsed';
  const saved=await page.evaluate(key=>localStorage.getItem(key),key),original=await api('GET','me');
  const trace={selections:[],sidebar:[]};
  const created=[];
  const input=()=>page.locator('.cv-composer-text');
  const row=id=>page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first();
  const expanded=()=>page.locator('.ui-shell-collapse').getAttribute('aria-expanded');
  const expand=async()=>{if(await expanded()==='false')await page.getByRole('button',{name:'Expand sidebar',exact:true}).click();};
  const ready=async target=>{
    await until(()=>input().getAttribute('data-composer-owner'),owner=>owner?.endsWith(':'+target.id),'composer is patched for selected target');
    await until(()=>input().evaluate(element=>element===document.activeElement&&!element.readOnly&&!element.disabled),Boolean,'ready selected composer has keyboard focus');
    trace.selections.push({id:target.id,owner:await input().getAttribute('data-composer-owner'),active:await input().evaluate(element=>element===document.activeElement)});
  };
  const select=async target=>{await row(target.id).click();await ready(target);};
  try{
    await page.setViewportSize({width:1440,height:1000});await expand();
    const a=await api('POST','agents',{title:'UI selection focus alpha'});created.push(a.id);
    const b=await api('POST','agents',{title:'UI selection focus beta'});created.push(b.id);
    await check('explicit pointer, keyboard, same-agent, favorite and launcher selections focus the correct draft',async()=>{
      await select(a);await page.keyboard.type('Alpha unsent draft');
      await select(b);await page.keyboard.type('Beta unsent draft');
      await row(a.id).focus();await page.keyboard.press('Enter');await ready(a);
      assert.equal(await input().inputValue(),'Alpha unsent draft');
      await select(a);assert.equal(await input().inputValue(),'Alpha unsent draft','same-agent activation is a new focus intent');
      await row(a.id).click({button:'right'});
      await page.getByRole('menuitem',{name:'Favorite',exact:true}).click();
      const favorite=page.locator(`.ui-shell-favorite-row[data-agent-id="${a.id}"]`);
      await favorite.waitFor();await select(b);await favorite.click();await ready(a);
      await page.getByRole('button',{name:'Find agent',exact:true}).click();
      await page.getByRole('combobox',{name:'Find agent',exact:true}).fill(b.title);
      await page.keyboard.press('Enter');await page.getByRole('dialog',{name:'Agents',exact:true}).waitFor({state:'detached'});await ready(b);
      assert.equal(await input().inputValue(),'Beta unsent draft');
      await page.getByRole('button',{name:'Find agent',exact:true}).click();
      await page.getByRole('combobox',{name:'Find agent',exact:true}).fill(a.title);
      await page.getByRole('option').filter({hasText:a.title}).click();await ready(a);
      assert.equal(await input().inputValue(),'Alpha unsent draft');
    });
    await check('browser Back and Forward are explicit selections while initial URL projection does not steal focus',async()=>{
      await select(a);await select(b);
      await page.goBack();await ready(a);await page.keyboard.type(' Back');
      assert.equal(await input().inputValue(),'Alpha unsent draft Back');
      await page.goForward();await ready(b);await page.keyboard.type(' Forward');
      assert.equal(await input().inputValue(),'Beta unsent draft Forward');
      const bootstrap=await page.context().newPage();
      try{
        const bootstrapUrl=new URL(page.url());bootstrapUrl.hash=`saturn/chat/${a.id}`;await bootstrap.goto(bootstrapUrl.href);
        await bootstrap.locator('[data-production-ui="opt-in"]').waitFor();
        const bootstrapInput=bootstrap.locator('.cv-composer-text');
        await until(()=>bootstrapInput.getAttribute('data-composer-owner'),owner=>owner?.endsWith(':'+a.id),'initial URL selected correct agent');
        await bootstrap.waitForTimeout(600);
        assert.equal(await bootstrapInput.evaluate(element=>element===document.activeElement),false,'initial URL projection is not a user focus intent');
      }finally{await bootstrap.close();}
      // Keep later draft assertions keyed to their original intentional values.
      await input().fill('Beta unsent draft');await select(a);await input().fill('Alpha unsent draft');await select(b);
    });
    await check('last explicit selection wins and unrelated live updates do not steal input focus',async()=>{
      await expand();
      await page.evaluate(([a,b])=>{document.querySelector(`.ui-shell-agent-row[data-agent-id="${a}"]`).click();document.querySelector(`.ui-shell-agent-row[data-agent-id="${b}"]`).click();},[a.id,b.id]);
      await ready(b);assert.equal(await input().inputValue(),'Beta unsent draft');
      await page.getByRole('button',{name:'Find agent',exact:true}).click();
      const search=page.getByRole('combobox',{name:'Find agent',exact:true});await search.fill('Unrelated search draft');
      const background=await api('POST','agents',{title:'UI selection focus background'});created.push(background.id);
      await until(()=>page.locator(`.ui-shell-agent-row[data-agent-id="${background.id}"]`).count(),n=>n>0,'real background graph SSE projected');
      assert(await search.evaluate(element=>element===document.activeElement));assert.equal(await search.inputValue(),'Unrelated search draft');
      await page.getByRole('button',{name:'Close Agents',exact:true}).click();
      // A later explicit focus transfer cancels a still-deferred selection request.
      await row(a.id).click();await page.getByRole('button',{name:'Find agent',exact:true}).click();
      await page.getByRole('dialog',{name:'Agents',exact:true}).waitFor();
      await search.fill('Later user intent');await page.waitForTimeout(600);
      assert(await search.evaluate(element=>element===document.activeElement));
      await page.getByRole('button',{name:'Close Agents',exact:true}).click();
    });
    const heldSend=async(mode)=>{
      await select(a);await input().fill(`UI selection focus delayed readiness ${mode}.`);
      let release;const gate=new Promise(resolve=>{release=resolve;}),active=new Set();let seen=0;
      const pattern=`**/api/v1/agents/${a.id}/*`;
      const handler=route=>{const task=(async()=>{if(route.request().method()==='POST'&&['inbox','priority'].includes(new URL(route.request().url()).pathname.split('/').at(-1))){seen++;await gate;}await route.continue();})();active.add(task);task.then(()=>active.delete(task),()=>active.delete(task));return task;};
      await page.route(pattern,handler);
      try{
        const response=await withResponse(page,response=>response.request().method()==='POST'&&new RegExp(`/api/v1/agents/${a.id}/(inbox|priority)$`).test(new URL(response.url()).pathname),async()=>{
          await page.locator('.cv-send').click();await until(()=>seen,n=>n===1,'outgoing send is held before backend');
          await select(b);await row(a.id).click();
          await until(()=>input().getAttribute('data-composer-owner'),owner=>owner?.endsWith(':'+a.id),'pending-send owner is selected');
          assert(await input().evaluate(element=>element.readOnly));
          if(mode==='cancel'){
            await page.getByRole('button',{name:'Find agent',exact:true}).click();
            await page.getByRole('combobox',{name:'Find agent',exact:true}).fill('Later intent while sending');
          }
          await page.waitForTimeout(1200);
          if(mode==='auth'){
            await page.getByRole('button',{name:'Open Settings',exact:true}).click();
            const settings=page.locator('#settings-lane-dialog'),category=settings.locator('#settings-category');
            if(await category.isVisible())await category.selectOption({label:'Account'});else await settings.getByRole('button',{name:'Account',exact:true}).click();
            await settings.getByRole('button',{name:'Sign out',exact:true}).click();
            await page.locator('[data-production-ui="opt-in"]').waitFor({state:'detached'});
          }
          release();
        });
        if(mode==='auth'){
          const other=await api('POST','login',{display_name:'UI selection focus isolated human'});assert.notEqual(other.id,original.id);
          await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
          await until(()=>input().getAttribute('data-composer-owner'),owner=>owner?.endsWith(':'+a.id),'new session owns the bootstrap composer');
          assert.equal(await input().evaluate(element=>element===document.activeElement),false,'previous session deferred focus does not survive auth replacement');
        }else if(mode==='ready'){
          assert(response.ok());
          await ready(a);await page.keyboard.type('After delayed readiness');assert.equal(await input().inputValue(),'After delayed readiness');
        }else{
          await until(()=>input().evaluate(element=>!element.readOnly),Boolean,'cancelled request becomes ready');
          const search=page.getByRole('combobox',{name:'Find agent',exact:true});assert(await search.evaluate(element=>element===document.activeElement));
          assert.equal(await search.inputValue(),'Later intent while sending');await page.getByRole('button',{name:'Close Agents',exact:true}).click();
        }
      }finally{
        release();while(active.size)await Promise.all([...active]);await page.unroute(pattern,handler);
        if(mode==='auth'){await api('POST','login',{display_name:original.display_name,existing:true});await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await expand();}
      }
      await select(a);await input().fill('Alpha unsent draft');await select(b);
    };
    await check('selection focus survives a slow prior send until the owned composer is actually ready',async()=>{await heldSend('ready');});
    await check('a later explicit input intent cancels focus while a prior send is still pending',async()=>{await heldSend('cancel');});
    await check('sign-out and another authenticated session cannot inherit a deferred composer focus intent',async()=>{await heldSend('auth');});
    await check('new sidebar preference initializes without writes and persists open and closed hard reloads',async()=>{
      await page.evaluate(key=>localStorage.removeItem(key),key);await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
      assert.equal(await expanded(),'true','clean desktop default remains expanded');
      assert.equal(await page.evaluate(key=>localStorage.getItem(key),key),null,'initial mount does not clobber preference');
      await page.getByRole('button',{name:'Collapse sidebar',exact:true}).click();
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();assert.equal(await expanded(),'false');
      trace.sidebar.push({reload:'collapsed',value:await page.evaluate(key=>localStorage.getItem(key),key)});
      await page.getByRole('button',{name:'Expand sidebar',exact:true}).click();
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();assert.equal(await expanded(),'true');
      trace.sidebar.push({reload:'expanded',value:await page.evaluate(key=>localStorage.getItem(key),key)});
      await select(a);assert.equal(await input().inputValue(),'Alpha unsent draft','sidebar refresh does not erase agent drafts');
    });
    await check('one sidebar preference persists both states on narrow reloads and across viewport changes',async()=>{
      await page.setViewportSize({width:390,height:844});
      await until(expanded,value=>value==='true','stored open state is shared with the narrow overlay');
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
      assert.equal(await expanded(),'true','open narrow overlay survives hard reload');
      assert.equal(await page.evaluate(key=>localStorage.getItem(key),key),'false');
      const backdrop=page.getByRole('button',{name:'Close navigation',exact:true}),bounds=await backdrop.boundingBox();
      assert(bounds&&bounds.width>300,'narrow backdrop has a visible area outside the expanded sidebar');
      await backdrop.click({position:{x:bounds.width-8,y:bounds.height/2}});
      assert.equal(await expanded(),'false');assert.equal(await page.evaluate(key=>localStorage.getItem(key),key),'true');
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();assert.equal(await expanded(),'false','closed narrow sidebar survives hard reload');
      await page.setViewportSize({width:1440,height:1000});await until(expanded,value=>value==='false','narrow dismissal is the same desktop preference');
      await expand();await page.setViewportSize({width:390,height:844});await until(expanded,value=>value==='true','desktop toggle is shared immediately with narrow');
      await select(b);assert.equal(await expanded(),'false','explicit narrow agent selection dismisses and stores the shared state');
      assert.equal(await page.evaluate(key=>localStorage.getItem(key),key),'true');
      assert.equal(await input().inputValue(),'Beta unsent draft');
      await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();assert.equal(await expanded(),'false');
      await expand();await page.keyboard.press('Escape');assert.equal(await expanded(),'false','Escape dismisses the shared overlay');
      await page.evaluate(key=>localStorage.removeItem(key),key);await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
      assert.equal(await expanded(),'false','no-pref narrow fallback remains closed');assert.equal(await page.evaluate(key=>localStorage.getItem(key),key),null,'responsive fallback does not persist on mount');
      await expand();await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();assert.equal(await expanded(),'true');
      await page.setViewportSize({width:1440,height:1000});await until(expanded,value=>value==='true','narrow explicit open is the shared desktop state');
    });
  }finally{
    const dialog=page.getByRole('dialog',{name:'Agents',exact:true});if(await dialog.isVisible())await page.getByRole('button',{name:'Close Agents',exact:true}).click();
    await page.setViewportSize(viewport);
    await page.evaluate(({key,saved})=>saved===null?localStorage.removeItem(key):localStorage.setItem(key,saved),{key,saved});
    for(const id of created)await api('POST',`agents/${id}/terminate`);
    await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();await expand();await select(agent);
    await page.evaluate(({key,saved})=>saved===null?localStorage.removeItem(key):localStorage.setItem(key,saved),{key,saved});
    fs.writeFileSync(path.join(output,'selection-focus-state.json'),JSON.stringify(trace,null,2));
  }
};
