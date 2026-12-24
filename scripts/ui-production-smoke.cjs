// Real authenticated App/controllers. The server is isolated deterministic REST+
// SSE transport; this is not a live-runtime certification.
const assert = require('node:assert/strict');
const {chromium} = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
assert.ok(['127.0.0.1','localhost'].includes(base.hostname), 'test-control server is loopback only');
const delay = ms => new Promise(resolve=>setTimeout(resolve,ms));
async function until(read, check, label) {
  const deadline=Date.now()+10000;
  do { const result=await read(); if(check(result)) return result; await delay(50); } while(Date.now()<deadline);
  throw new Error(`Timed out: ${label}`);
}
(async()=>{
  const browser=await chromium.launch({headless:true,...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
  const context=await browser.newContext({viewport:{width:1440,height:900},timezoneId:'UTC'});
  await context.routeWebSocket('**/ws', socket=>{
    socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));
    socket.onMessage(()=>{});
  });
  const control=async payload=>{
    const r=await context.request.post(new URL('/__test/control',base).href,{data:payload});
    assert.equal(r.status(),200);
  };
  const state=async()=>(await context.request.get(new URL('/__test/state',base).href)).json();
  const requests=async(method,path)=>(await state()).requests.filter(r=>r.method===method&&r.path===path);
  const page=await context.newPage(), errors=[];
  page.on('pageerror',error=>errors.push(error.message));
  // Did the agent-switch glass cover the content at all while `act` ran? It
  // arms in the same render that moves the rail highlight, so an `act` that
  // waits for the highlight has already been observed.
  const glassPlays=async act=>{
    await page.evaluate(()=>{
      const glass=document.querySelector('.ui-switch-glass');window.glassSeen=false;
      window.glassWatch?.disconnect();
      window.glassWatch=new MutationObserver(()=>{if(glass.dataset.active==='true')window.glassSeen=true;});
      window.glassWatch.observe(glass,{attributes:true,attributeFilter:['data-active']});
    });
    await act();
    const seen=await page.evaluate(()=>window.glassSeen||document.querySelector('.ui-switch-glass').dataset.active==='true');
    await page.waitForFunction(()=>document.querySelector('.ui-switch-glass').dataset.active==='false');
    return seen;
  };
  const select=async name=>{
    await page.locator('.ui-shell-agent-row').filter({hasText:name}).first().click();
    await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:name}).first().waitFor();
  };
  try {
    // Atlas waits on Juniper, so the Work dock maps both agents.
    await control({reset:true,work:{agents:[{id:'atlas',name:'Atlas',status:'idle'},
      {id:'juniper',name:'Juniper',status:'idle'},{id:'missing',name:'Offline',status:'idle'}],edges:[
      {callback_id:'stale-wait',from:'atlas',to:'missing',created_at:'2026-01-01T00:00:00Z'},
      {callback_id:'test-wait',from:'atlas',
      to:'juniper',created_at:'2026-01-01T00:00:00Z'}]}});
    const url=new URL(base);url.searchParams.set('ui-production','1');
    await page.goto(url.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.waitForFunction(()=>{
      const shell=document.querySelector('.ui-shell'), sidebar=document.querySelector('.ui-shell-sidebar');
      return shell && sidebar && Math.abs(shell.getBoundingClientRect().height-innerHeight)<1 &&
        Math.abs(sidebar.getBoundingClientRect().width-280)<1;
    });
    await page.waitForFunction(()=>getComputedStyle(document.querySelector('[data-production-ui]')).getPropertyValue('--ui-bg').trim()==='#0a0b0c');
    const theme=await page.locator('[data-production-ui]').evaluate(node=>({background:getComputedStyle(node).getPropertyValue('--ui-bg').trim(),font:getComputedStyle(node).fontSize}));
    assert.deepEqual(theme,{background:'#0a0b0c',font:'13px'},'real production root mounts the shared foundation, not legacy defaults');
    assert.equal(await page.locator('link[rel=stylesheet]').evaluateAll(nodes=>nodes.filter(n=>/\/ui-dxh[^/]*\.css(?:$|\?)/.test(n.href)).length),1,'one shared foundation stylesheet');
    assert.equal(await page.locator('#canvas').count(),0,'legacy controllers/tree not mounted beside opt-in');
    const input=page.locator('.cv-composer-text');
    assert.equal(await input.count(),1,'one persistent composer');
    assert.ok(await input.evaluate(el => el.clientHeight === el.offsetHeight),
      'empty composer leaves a full line unobstructed by scrollbars');
    const inputNode=await input.elementHandle();
    // Bootstrap reads the graph, and so does the stream's first reset.
    let snapshot=await until(state,s=>s.requests.filter(r=>r.path==='/graph').length>=2,'graph read after the stream opens');
    assert.equal(snapshot.requests.filter(r=>r.path==='/graph').length,2);
    assert.equal(snapshot.requests.filter(r=>r.path==='/me').length,1);
    assert.equal(snapshot.sse_total,1,'only existing App EventSource');

    await select('Atlas');
    await page.locator('.cv-transcript').getByText('A real adapter renders this history.',{exact:false}).waitFor();
    const dates = await page.locator('.cv-transcript .cv-message-date').evaluateAll(nodes => nodes.map((node, i) => {
      const date = new Date((i + 1) * 1000);
      return [node.dateTime === date.toISOString(), node.textContent === date.toLocaleString('en-US', {
        weekday: 'short', month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit',
      })];
    }));
    assert.deepEqual(dates, [[true,true],[true,true]], 'history dates keep ISO metadata and browser-local formatting');
    await input.fill('Atlas draft stays local');
    await select('Juniper');
    assert.equal(await input.inputValue(),'','other agent does not borrow Atlas draft');
    await input.fill('Juniper draft stays local');
    await select('Atlas');
    assert.equal(await input.inputValue(),'Atlas draft stays local');
    assert.ok(await input.evaluate((node, original)=>node===original,inputNode),'selection retains composer DOM');
    assert.equal(await page.locator('.cv-composer-text').count(),1);

    // A late history page for the previous selection cannot replace the
    // current agent's history or steal its retained composer draft.
    const juniperSync='/agents/juniper/history/sync';
    const stalePage={mode:'replace',checkpoint:{boot:'stale-boot',seq:'1'},older_cursor:null,receipts:{},
      rows:[{role:'assistant',content:'Stale Juniper reply',created_at:3,seq:1,from:'juniper'}]};
    await control({responses:{[`POST ${juniperSync}`]:{body:stalePage}},delays:{[`POST ${juniperSync}`]:1000}});
    // Use a fresh page for an uncached Juniper history request.
    await page.reload();await page.locator('[data-production-ui="opt-in"]').waitFor();
    const admitted=(await requests('POST',juniperSync)).length;
    // Leaving a conversation may cancel its read instead of ignoring the page.
    let lateSettled=false;
    for(const event of ['requestfinished','requestfailed'])
      page.on(event,r=>{lateSettled||=new URL(r.url()).pathname==='/api/v1'+juniperSync;});
    await select('Juniper');
    await until(()=>requests('POST',juniperSync),r=>r.length>admitted,'delayed history sync admitted');
    assert.equal(lateSettled,false,'the page is still in flight when the selection moves');
    await select('Atlas');await input.fill('Atlas draft survives stale history');
    await until(()=>lateSettled,Boolean,'late history sync settles');
    await page.locator('.cv-transcript').getByText('A real adapter renders this history.',{exact:false}).waitFor();
    assert.equal(await page.locator('.cv-transcript').getByText('Stale Juniper reply',{exact:true}).count(),0);
    assert.equal(await input.inputValue(),'Atlas draft survives stale history');
    await control({responses:{},delays:{}});

    // Canonical queue removal is a DELETE, not delete/repost or priority send.
    const queued={id:'test-queued',from_agent:'test-user',sender:{kind:'user',id:'test-user'},
      payload:'Synthetic queued note',msg_type:'standard',priority:false,created_at:5};
    await control({inbox:{atlas:[queued]},events:[{name:'message.sent',data:{type:'message_sent',
      id:queued.id,to:'atlas',sender:queued.sender,
      payload:queued.payload,msg_type:'standard',urgency:'normal',created_at:5,workstream:null,attachments:[]}}]});
    const queueRow=page.locator('.cv-queue-item').filter({hasText:'Synthetic queued note'});
    await queueRow.waitFor();
    assert.equal(await queueRow.getByRole('button',{name:'Edit',exact:true}).count(),0);
    assert.equal(await queueRow.getByRole('button',{name:'Send now',exact:true}).count(),0);
    await queueRow.getByRole('button',{name:'Remove',exact:true}).click();
    await queueRow.waitFor({state:'hidden'});
    assert.equal((await requests('DELETE','/agents/atlas/inbox/test-queued')).length,1);
    assert.equal((await requests('POST','/agents/atlas/priority')).length,0);

    // The queued send also lists Atlas under Recent; use its Agents row.
    await page.getByRole('region',{name:'Agents',exact:true}).locator('.ui-shell-agent-row[data-agent-id="atlas"]').click({button:'right'});
    const agentMenu=page.getByRole('menu',{name:'Atlas actions',exact:true});await agentMenu.waitFor();
    assert.equal(await page.getByRole('button',{name:'Delete',exact:true}).count(),0,'unverified delete semantics hidden');
    await agentMenu.getByRole('menuitem',{name:'Favorite',exact:true}).click();
    const favorites=page.getByRole('button',{name:/^Favorites · 1 agent$/});
    await favorites.waitFor();
    await favorites.click(); assert.equal(await favorites.getAttribute('aria-expanded'),'false');
    await favorites.press('Enter'); assert.equal(await favorites.getAttribute('aria-expanded'),'true');
    await favorites.press('Space'); assert.equal(await favorites.getAttribute('aria-expanded'),'false');
    await favorites.click();

    // Test the real runtime status subscription and verified retry wrapper.
    await control({events:[{name:'agent.status_changed',data:{type:'agent_status_changed',id:'atlas',status:'errored'}}]});
    // Retry runs without a dialog; only Stop confirms.
    await page.locator('.ui-shell-header').getByRole('button',{name:'Retry',exact:true}).click();
    await until(()=>requests('POST','/agents/atlas/retry'),r=>r.length===1,'one retry POST');
    assert.equal(await page.getByRole('dialog').count(),0,'retry needs no confirmation');
    assert.equal(await page.getByRole('button',{name:'Resume',exact:true}).count(),0,'no invented pause/resume semantics');

    // The agent-switch glass plays only for Work map navigation, never for
    // left-sidebar picks (with or without the drawer open).
    assert.equal(await glassPlays(()=>select('Juniper')),false,'rail pick swaps without the glass');
    await page.getByRole('button',{name:'Open Loadout',exact:true}).click();
    const mapNode=name=>page.locator('.work-dock .work-map-node').filter({hasText:name});
    await mapNode('Atlas').waitFor();
    const dock=page.locator('.work-dock');
    assert.equal(await page.locator('.work-map').count(),1,'only one map with the drawer open');
    const priority=page.locator('.cv-priority input');
    await dock.getByRole('button',{name:'Collapse work map'}).press('Enter');
    await input.fill('Tall draft\n'.repeat(40));
    await until(()=>input.evaluate(el=>el.offsetHeight),h=>h>=350,'tall draft grows with dock collapsed');
    await dock.getByRole('button',{name:'Expand work map'}).press('Space');
    await mapNode('Atlas').waitFor();
    await until(()=>input.evaluate(el=>{
      const form=el.closest('.cv-composer');
      return form.querySelector('.cv-composer-footer').getBoundingClientRect().bottom <= form.getBoundingClientRect().bottom;
    }),Boolean,'expanded dock leaves room for the send controls');
    await input.fill('Check this before shipping');
    await priority.check();
    await input.evaluate(el=>el.setSelectionRange(6,10,'backward'));
    const selection=()=>input.evaluate(el=>[el.value,el.selectionStart,el.selectionEnd,el.selectionDirection]);
    const draft=await selection();
    const picker=dock.getByLabel("Switch chat");
    await picker.selectOption("missing");
    assert.equal(await picker.inputValue(),"juniper","rejected picks must not mislabel the recipient");
    const geometry=()=>dock.locator('.work-map-node').evaluateAll(nodes=>nodes.map(el=>{
      const box=el.getBoundingClientRect(), field=el.closest('.work-map').getBoundingClientRect();
      return [el.dataset.id, box.x-field.x, box.y-field.y];
    }));
    const before=await geometry();
    await dock.getByRole('button',{name:'Collapse work map'}).press('Enter');
    await page.locator('.work-map').waitFor({state:'hidden'});
    await dock.getByRole('button',{name:'Expand work map'}).press('Space');
    await mapNode('Atlas').waitFor();
    assert.deepEqual(await geometry(),before,'restoring the dock keeps the camera');
    assert.equal(await glassPlays(async()=>{
      await mapNode('Atlas').click();
      await page.locator('.ui-shell-agent-row[aria-current="page"]').filter({hasText:'Atlas'}).first().waitFor();
    }),true,'Work map navigation plays the glass');
    assert.equal(await glassPlays(()=>select('Juniper')),false,'rail pick with the drawer open swaps without the glass');
    assert.deepEqual(await selection(),draft);
    assert.ok(await priority.isChecked());
    assert.deepEqual(await geometry(),before,"switching chats does not move nodes");

    // Shortcut hints are off by default: hovering the Work map keeps the zoom
    // hint hidden, but a plain wheel (trying to scroll the map) flashes it.
    const workMap=page.locator('.work-dock .work-map').first();
    const hintShown=()=>workMap.locator('.work-map-hint').evaluate(h=>{const c=getComputedStyle(h);return c.display!=='none'&&c.opacity!=='0';});
    const mapBox=await workMap.boundingBox();
    await page.mouse.move(mapBox.x+mapBox.width/2,mapBox.y+mapBox.height/2);
    await page.waitForTimeout(800);
    assert.equal(await hintShown(),false,'hover hint follows the shortcut-hints setting');
    await page.mouse.wheel(0,40);
    await workMap.locator('.work-map-hint').evaluate(h=>new Promise((ok,no)=>{const t0=performance.now();
      (function poll(){const c=getComputedStyle(h);c.display!=='none'&&c.opacity==='1'?ok():performance.now()-t0>1200?no(new Error('plain wheel did not show the zoom hint')):requestAnimationFrame(poll);})();}));

    // Keyboard-open keeps the opener inert through the transition, then moves
    // focus inside; Escape restores the opener only after the drawer closes.
    await page.getByRole('button',{name:'Close Loadout',exact:true}).click();
    const openLoadout = page.getByRole('button',{name:'Open Loadout',exact:true});
    await openLoadout.press('Enter');
    await page.waitForFunction(()=>document.activeElement?.classList.contains('ui-shell-loadout-close'));
    assert.equal(await openLoadout.count(),0,'open drawer hides the opener from keyboard and assistive technology');
    await page.keyboard.press('Escape');
    await page.waitForFunction(()=>{
      const info=document.querySelector('.ui-shell-info');
      return info===document.activeElement && !info.inert && getComputedStyle(info).opacity==='1';
    });

    snapshot=await state();
    assert.deepEqual(snapshot.unexpected,[],'all API operations use explicit existing transport contracts');
    assert.deepEqual(errors,[]);
    console.log('PASS real opt-in adapters: authenticated bootstrap, one composer/per-agent drafts, stale history isolation, canonical queue delete, graph/status, Favorites and lifecycle transport, Work-map-only switch glass, plain-wheel zoom hint');
  } finally {await context.close();await browser.close();}
})().catch(error=>{console.error(error);process.exit(1);});
