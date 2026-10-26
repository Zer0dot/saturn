const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');

async function runScrollLoadout({page,context,api,check,until,output,awaitProcessed}) {
  assert.equal(new URL(page.url()).hostname,'127.0.0.1');
  const receipt={kind:'isolated real runtime/dispatcher/REST/SSE/history; scripted model only',poses:[],errors:[]};
  const isolated=await context.browser().newContext({storageState:await context.storageState(),viewport:{width:1174,height:900}});
  await isolated.addInitScript(()=>{
    const settings=JSON.parse(localStorage.getItem('saturn_settings_ui')||'{}');
    localStorage.setItem('saturn_settings_ui',JSON.stringify({...settings,typewriter_enabled:false}));
    localStorage.setItem('saturn_ui_sidebar_collapsed','true');
  });
  const view=await isolated.newPage();view.on('pageerror',error=>receipt.errors.push(error.message));
  let target;const seeds=[];
  const port=()=>view.locator('.cv-transcript');
  const drawer=()=>view.locator('aside.ui-shell-loadout');
  const snapshot=()=>port().evaluate(node=>{
    const boundary=node.getBoundingClientRect().top;
    const anchor=[...node.querySelectorAll('[data-entry-id]')].find(entry=>entry.getBoundingClientRect().bottom>boundary);
    return{top:node.scrollTop,max:node.scrollHeight-node.clientHeight,anchor:anchor?.dataset.entryId,offset:anchor?.getBoundingClientRect().top-boundary};
  });
  const take=async label=>{const state=await snapshot();receipt.poses.push({label,...state});return state;};
  const same=(before,after)=>{assert.equal(after.anchor,before.anchor,'same canonical reading message');if(before.anchor===undefined){assert.equal(after.top,before.top);return;}assert(Math.abs(after.offset-before.offset)<=2,`reading offset ${before.offset} → ${after.offset}`);};
  const read=async()=>{
    await port().evaluate((node,id)=>{const anchor=id&&node.querySelector(`[data-entry-id="${id}"]`);node.scrollTop=anchor?node.scrollTop+anchor.getBoundingClientRect().top-node.getBoundingClientRect().top+30:(node.scrollHeight-node.clientHeight)*.4;node.dispatchEvent(new Event('scroll'));},seeds[4]?.id);
    await view.locator('.cv-jump button').waitFor();await view.waitForTimeout(80);
    return snapshot();
  };
  const loadout=async open=>{
    if(await drawer().getAttribute('data-open')!==String(open)){
      if(open)await view.getByRole('button',{name:'Open Loadout',exact:true}).click();
      else await drawer().getByRole('button',{name:'Close Loadout',exact:true}).click();
    }
    await until(()=>drawer().getAttribute('data-open'),state=>state===String(open),'Loadout toggle');
    await view.waitForTimeout(350);
  };
  const finished=async()=>{
    const history=await until(()=>api('GET',`agents/${target.id}/history?limit=100&order=asc`),rows=>rows.some(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes('Scroll-reading-69.')),'scripted stream canonical history');
    await until(()=>port().locator('[data-entry-id$="-stream"]').count(),count=>count===0,'stream hands off to canonical history');
    await view.waitForTimeout(180);receipt.history=history;return history;
  };
  try{
    target=await api('POST','agents',{title:'UI scroll Loadout regression'});receipt.agent=target.id;
    const url=new URL(page.url());url.hash=`saturn/chat/${target.id}`;await view.goto(url.href);
    await until(()=>port().getAttribute('id'),id=>id===`production-history-${target.id}`,'isolated selected conversation');
    const empty=await snapshot();await loadout(true);await loadout(false);same(empty,await take('empty-loadout'));
    await check('stream completion preserves a reader inside the live response and keeps canonical history singular',async()=>{
      const sent=await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle scroll handoff.'});receipt.sent=sent.id;
      const paragraph=port().locator('[data-entry-id$="-stream"] p').filter({hasText:'Scroll-reading-20.'});await paragraph.waitFor();
      await port().locator('[data-entry-id$="-stream"] p').filter({hasText:'Scroll-reading-50.'}).waitFor();
      await until(()=>snapshot(),state=>state.max-state.top<=3,'new stream follows bottom before manual reading');
      await paragraph.evaluate(node=>{const p=node.closest('.cv-transcript');p.scrollTop+=node.getBoundingClientRect().top-p.getBoundingClientRect().top+30;p.dispatchEvent(new Event('scroll'));});
      const before=await take('stream-reading');assert(before.top<before.max-100);await view.locator('.cv-jump button').waitFor();
      await finished();await awaitProcessed(sent.id);const after=await take('stream-finished');
      assert(Math.abs(after.top-before.top)<=2,`stream completion moved reader ${before.top} → ${after.top}`);
      assert(after.top<after.max-100,'reader did not follow completion to bottom');
      assert.equal(await port().locator('.cv-assistant p').filter({hasText:'Scroll-reading-20.'}).count(),1);
      await view.locator('.cv-jump button').click();await until(()=>snapshot(),state=>state.max-state.top<=2,'deliberate Jump Latest');
    });
    await check('Loadout open, close and responsive reflow preserve canonical message plus offset',async()=>{
      assert.equal((await api('GET','dispatcher/status')).paused,false,'isolated suite dispatch is running');
      await api('POST','dispatcher/pause');
      try{for(let index=0;index<10;index++)seeds.push(await api('POST',`agents/${target.id}/inbox`,{payload:`UI lifecycle scroll seed ${index}.\n\n`+'Canonical reading context wraps across widths. '.repeat(30)}));}
      finally{await api('POST','dispatcher/resume');}
      for(const sent of seeds)await awaitProcessed(sent.id);
      await until(()=>port().locator(`[data-entry-id="${seeds[9].id}"]`).count(),count=>count===1,'distinct canonical history messages rendered');
      receipt.seeds=seeds.map(row=>row.id);
      for(const width of [1440,1174,900,700]){
        await view.setViewportSize({width,height:900});await loadout(false);
        const closed=await read();await loadout(true);same(closed,await take(`open-${width}`));
        const open=width>1120?await read():closed;await loadout(false);same(open,await take(`close-${width}`));
      }
      await view.setViewportSize({width:1174,height:900});await loadout(true);const before=await read();
      await view.setViewportSize({width:1440,height:1000});await view.waitForTimeout(350);same(before,await take('resize-open'));
      await loadout(false);await view.screenshot({path:path.join(output,'scroll-loadout-reading.png')});
    });
    await check('canonical m shortcut toggles Loadout while input, IME, repeat and modifier keys remain native',async()=>{
      await loadout(false);await port().focus();await view.keyboard.press('m');await until(()=>drawer().getAttribute('data-open'),open=>open==='true','m opens Loadout');
      await view.keyboard.press('m');await until(()=>drawer().getAttribute('data-open'),open=>open==='false','m closes Loadout');
      const input=view.locator('.cv-composer-text');await input.fill('Unsent scroll draft');await input.press('m');assert.equal(await input.inputValue(),'Unsent scroll draftm');
      assert.equal(await drawer().getAttribute('data-open'),'false');
      await port().focus();
      for(const event of [{key:'m',isComposing:true},{key:'m',repeat:true},{key:'m',ctrlKey:true},{key:'m',altKey:true},{key:'M',shiftKey:true}]){
        await port().evaluate((node,event)=>node.dispatchEvent(new KeyboardEvent('keydown',{bubbles:true,cancelable:true,...event})),event);
        assert.equal(await drawer().getAttribute('data-open'),'false');
      }
      assert.equal(await input.inputValue(),'Unsent scroll draftm');
    });
    await check('following bottom survives streamed completion and Loadout reflow without browser errors',async()=>{
      await view.locator('.cv-jump button').click();
      const sent=await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle scroll handoff.'});
      await port().locator('[data-entry-id$="-stream"]').waitFor();
      await until(()=>snapshot(),state=>state.max-state.top<=2,'new stream follows bottom');
      await loadout(true);await until(()=>snapshot(),state=>state.max-state.top<=2,'following after open');
      await loadout(false);await until(()=>snapshot(),state=>state.max-state.top<=2,'following after close');
      await until(()=>api('GET',`agents/${target.id}/history?limit=100&order=asc`),rows=>rows.filter(row=>row.role.toLowerCase()==='assistant'&&JSON.stringify(row.content).includes('Scroll-reading-69.')).length===2,'second real response completes');
      await until(()=>port().locator('[data-entry-id$="-stream"]').count(),count=>count===0,'second handoff');
      await awaitProcessed(sent.id);await until(()=>snapshot(),state=>state.max-state.top<=2,'completion stays at bottom');await take('follow-finished');assert.deepEqual(receipt.errors,[]);
    });
    await check('m remains text in the actual human question response input',async()=>{
      await loadout(false);await api('POST',`agents/${target.id}/priority`,{payload:'UI lifecycle ordinary callback.'});
      const answer=view.locator('.cv-request textarea').first();await answer.waitFor();await answer.fill('Question draft');await answer.press('m');
      assert.equal(await answer.inputValue(),'Question draftm');assert.equal(await drawer().getAttribute('data-open'),'false');assert.deepEqual(receipt.errors,[]);
    });
  }finally{
    await isolated.close();
    if(target)await api('POST',`agents/${target.id}/terminate`);
    fs.writeFileSync(path.join(output,'scroll-loadout.json'),JSON.stringify(receipt,null,2));
  }
}
module.exports={runScrollLoadout};
