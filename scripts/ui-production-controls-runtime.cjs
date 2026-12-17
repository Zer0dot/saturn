// Manual real-runtime diagnostic; only the model provider is scripted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {chromium} = require('playwright-core');
const {loadManifest, identity, validateResults, observeBrowserErrors} = require('./ui-runtime-profile.cjs');
const {withResponse} = require('./ui-observe-response.cjs');
const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
const {installLabelSampler, validateLabelSamples, validateDeclinePosts} = require('./ui-controls-observation.cjs');
const root = path.resolve(__dirname, '..');
const manifest = loadManifest(process.env.UI_RUNTIME_MANIFEST, root,
  execFileSync('git', ['rev-parse','HEAD'], {cwd:root, encoding:'utf8'}).trim());
assert.equal(manifest.profile, 'controls');
const base = new URL(process.env.UI_RUNTIME_URL);
assert.equal(base.hostname, '127.0.0.1', 'owned disposable loopback only');
assert.match(process.env.UI_RUNTIME_PROVIDER_CONTAINER, /^saturn-ui-regression-[a-f0-9]{12}$/);
const output = path.resolve(process.env.UI_RUNTIME_EVIDENCE);
const decline = 'User declined to answer.';
const marker = 'UI lifecycle controls labels.';
const labels = ['Inspect active request controls…', 'Check restored request state…'];
const fallbacks = ['Called search_agents…', 'Completed search_agents…'];
const sleep = ms => new Promise(resolve => setTimeout(resolve,ms));
async function until(read, predicate, label, timeout=20000) {
  const end = Date.now() + timeout;
  do { const value=await read(); if(predicate(value)) return value; await sleep(50); } while(Date.now()<end);
  throw new Error('Timed out: ' + label);
}
(async () => {
  const checks=[], failures=[], errors=[], posts=[], owned=[];
  const runIdentity=identity(manifest);
  const write=(name,value)=>fs.writeFileSync(path.join(output,name),JSON.stringify(value,null,2));
  const record=complete=>write('check-results.json',{...runIdentity,complete,checks,failures,errors});
  assert(!fs.existsSync(path.join(output,'check-results.json')),'fresh output required');
  const browser=await chromium.launch({headless:true,
    ...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
  const errorDiagnostics=observeBrowserErrors(browser,errors);
  const context=await browser.newContext({viewport:{width:1440,height:900},reducedMotion:'no-preference',
    recordVideo:{dir:output,size:{width:1440,height:900}}});
  await context.addInitScript(()=>{
    if(location.protocol==='http:'||location.protocol==='https:')
      localStorage.setItem('saturn_viz_tutorial_v2',JSON.stringify({completed:true}));
  });
  const page=await context.newPage();
  page.on('request',request=>{
    const pathname=new URL(request.url()).pathname;
    if(request.method()==='POST'&&pathname.startsWith('/api/v1/')) {
      let body; try {body=request.postDataJSON();} catch {body=null;}
      posts.push({path:pathname,body});
    }
  });
  const api=async(method,endpoint,data)=>{
    const response=await context.request.fetch(new URL('/api/v1/'+endpoint,base).href,
      {method,data,headers:{Origin:base.origin}});
    assert(response.ok(),`${method} ${endpoint}: ${response.status()} ${await response.text()}`);
    return response.status()===204?null:response.json();
  };
  const callback=id=>api('GET','callbacks/'+id);
  const pending=()=>api('GET','callbacks/pending');
  const expanded=id=>page.locator(`.cv-request[data-request-id="${id}"]`);
  const minimized=page.locator('.cv-composer > .cv-request-tab');
  const shot=name=>page.screenshot({path:path.join(output,name+'.png'),fullPage:true});
  const create=async title=>{const agent=await api('POST','agents',{title});owned.push(agent.id);return agent;};
  const open=async id=>{
    const url=new URL(base);url.searchParams.set('ui-production','1');url.hash='saturn/chat/'+id;
    await page.goto('about:blank');await page.goto(url.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator(`[data-conversation-id="production-history-${id}"]`).waitFor();
    await page.locator('.cv-composer-text').waitFor();
    assert.equal(new URL(page.url()).hash,'#saturn/chat/'+id);
  };
  const getPending=async agent=>{
    const rows=await until(pending,rows=>rows.some(row=>row.asker?.id===agent.id),'real ask_user callback');
    const selected=rows.filter(row=>row.asker?.id===agent.id);
    assert.equal(selected.length,1,'one ordinary callback per target');
    assert.equal(selected[0].sub_questions.length,2);
    assert.deepEqual(selected[0].sub_questions.map(row=>row.question),['Choose a color','Add a note']);
    return selected[0];
  };
  const ordinary=async title=>{
    const agent=await create(title);
    await api('POST',`agents/${agent.id}/inbox`,{payload:'UI lifecycle ordinary callback.'});
    const request=await getPending(agent);await open(agent.id);await expanded(request.id).waitFor();
    return {agent,request};
  };
  const idle=agent=>until(()=>api('GET','agents/'+agent.id),row=>row.status==='idle','provider turn completes before answering');
  const answerMatch=(agent,id)=>response=>{
    if(response.request().method()!=='POST'||new URL(response.url()).pathname!==`/api/v1/agents/${agent.id}/priority`)return false;
    try{return response.request().postDataJSON()?.callback_id===id;}catch{return false;}
  };
  const settled=async(id,payload)=>{
    const row=await until(()=>callback(id),row=>row.status==='fulfilled','selected callback settles');
    assert.equal(row.response_payload,payload);
    assert(!(await pending()).some(row=>row.id===id),'settled callback removed from pending collection');
    return row;
  };
  const refuse=async({agent,request})=>{
    await idle(agent);
    const before=posts.length;
    const response=await withResponse(page,answerMatch(agent,request.id),
      ()=>expanded(request.id).getByRole('button',{name:'Refuse to answer',exact:true}).click());
    assert(response.ok());await settled(request.id,decline);await sleep(350);
    assert.equal(posts.length-before,1,'refusal produces exactly one POST and no invented answer');
    validateDeclinePosts(posts,{agentId:agent.id,callbackId:request.id});
    await until(()=>expanded(request.id).count(),count=>count===0,'confirmed refusal clears the request');
    assert.equal(await minimized.count(),0);
    await until(()=>page.locator('.cv-transcript').innerText(),text=>text.includes(decline),'canonical refusal stays visible');
    assert(!(await page.locator('.cv-transcript').innerText()).includes('Do not submit this draft'),
      'refusal is not a fabricated answer from the populated draft');
  };
  const restore=async id=>{
    await minimized.click();
    await expanded(id).waitFor();assert.equal(await minimized.count(),0);
  };
  const minimize=async id=>{
    const before=posts.length;
    await expanded(id).getByRole('button',{name:'Minimize request',exact:true}).click();
    await minimized.waitFor();assert.equal(await expanded(id).count(),0);
    assert.equal(await minimized.innerText(),'2');
    assert.equal(posts.length,before,'minimize is presentation-only, not a submission');
    assert.equal((await callback(id)).status,'pending');
  };
  const check=async(name,action)=>{
    try{await action();checks.push({name,passed:true});console.log('PASS '+name);}
    catch(error){checks.push({name,passed:false,error:error.message});failures.push({name,error:error.stack});}
    finally{record(false);}
  };
  const liveLabels=async reduced=>{
    await page.emulateMedia({reducedMotion:reduced?'reduce':'no-preference'});
    const agent=await create('UI controls '+(reduced?'static':'motion'));await open(agent.id);
    await page.evaluate(installLabelSampler,{groupSelector:'details.cv-activity > summary .cv-inline-tool-label',
      labelSelector:'.cv-inline-tool-current[data-tool-label], .cv-inline-tool-previous[aria-hidden=true]',
      expandedSelector:'.cv-request[data-request-id]',minimizedSelector:'.cv-composer > .cv-request-tab'});
    try {
      await api('POST',`agents/${agent.id}/inbox`,{payload:marker});
      const request=await getPending(agent);await expanded(request.id).waitFor();
      await expanded(request.id).getByRole('button',{name:/^Question 2 of 2:/}).click();
      await expanded(request.id).getByRole('textbox',{name:'Answer: Add a note',exact:true}).fill('Retained during live labels');
      await minimize(request.id);
      const current=page.locator('details.cv-activity > summary .cv-inline-tool-current[data-tool-label]').last();
      await until(()=>current.innerText(),text=>fallbacks.includes(text),'latest inline fallback is actually rendered');
      await sleep(350);
      const frames=await page.evaluate(()=>{window.__controlsLabelSamples.stopped=true;return window.__controlsLabelSamples.frames;});
      write(reduced?'controls-reduced-motion.json':'controls-label-motion.json',frames);
      validateLabelSamples(frames,{labels,fallbacks,reduced,minimizedId:request.id,questionCount:request.sub_questions.length});
      assert(fallbacks.includes(await current.innerText()),'current label cannot retain earlier metadata');
      assert.equal((await callback(request.id)).status,'pending');
      assert.equal(await minimized.count(),1);
      await shot(reduced?'controls-05-static-fallback':'controls-04-live-fallback');
      await restore(request.id);
      assert.equal(await expanded(request.id).getByRole('textbox',{name:'Answer: Add a note',exact:true}).inputValue(),'Retained during live labels');
      await idle(agent);
      const history=await api('GET',`agents/${agent.id}/history?limit=200&order=asc`);
      const calls=history.flatMap(row=>Array.isArray(row.content)?row.content:[]).map(part=>part.ToolCall).filter(Boolean);
      const fixtureCalls=calls.filter(call=>call.call_id?.startsWith('controls-'));
      assert.deepEqual(fixtureCalls.map(call=>call.call_id),['controls-prompt','controls-redaction','controls-inspect','controls-check','controls-fallback']);
      assert.deepEqual(fixtureCalls.slice(2,4).map(call=>call.task_description),labels.map(label=>label.slice(0,-1)));
      assert(JSON.stringify(fixtureCalls[1]).includes('synthetic-controls-hidden'),'redaction control contains an actual synthetic credential');
      const activity=page.locator('.cv-activity');assert(await activity.count()>0,'tool activity details survive');
      for(const detail of await activity.all())if(await detail.getAttribute('open')===null)await detail.locator(':scope > summary').click();
      for(const detail of await page.locator('.cv-activity-event > details').all())
        if(await detail.getAttribute('open')===null)await detail.locator(':scope > summary').click();
      const details=page.locator('.cv-activity-detail[aria-label="bash · Completed"]');
      assert.equal(await details.count(),3,'all actual bash statuses remain inspectable');
      let redacted=false;
      for(const detail of await details.all()){
        assert.match(await detail.getAttribute('aria-label'),/completed/i);
        const text=await detail.innerText();
        assert(!text.includes('synthetic-controls-hidden'),'tool details redact synthetic credentials');
        redacted ||= text.includes('[REDACTED]');
      }
      assert(redacted,'synthetic credential control is actually redacted');
      await refuse({agent,request});
    } finally {
      try {
        const partial=await page.evaluate(()=>{window.__controlsLabelSamples.stopped=true;return window.__controlsLabelSamples.frames;});
        write(reduced?'controls-reduced-motion.json':'controls-label-motion.json',partial);
      } catch(error) {failures.push({name:'partial motion capture',error:error.message});}
    }
  };
  try{
    await api('POST','operator/session',{token:process.env.UI_RUNTIME_OPERATOR_TOKEN});
    await api('POST','login',{display_name:'UI lifecycle tester',existing:true});
    await api('POST','provider-keys',{provider:'moonshot',value:'ui-regression-non-production-gate-key'});
    await check('ordinary refusal resolves only its callback with the exact legacy decline',async()=>{
      const other=await ordinary('UI controls unaffected request');
      const selected=await ordinary('UI controls refused request');
      await expanded(selected.request.id).getByRole('button',{name:/^Question 2 of 2:/}).click();
      await expanded(selected.request.id).getByRole('textbox',{name:'Answer: Add a note',exact:true}).fill('Do not submit this draft');
      await refuse(selected);
      assert.equal((await callback(other.request.id)).status,'pending','other ordinary callback is untouched');
      assert((await pending()).some(row=>row.id===other.request.id));
      await shot('controls-01-explicit-refusal');
    });
    await check('minimize keeps the pending callback and draft then restores the same request for an answer',async()=>{
      const {agent,request}=await ordinary('UI controls answer after restore');
      await expanded(request.id).getByRole('button',{name:'Amber',exact:true}).click();
      await expanded(request.id).getByRole('textbox',{name:'Answer: Add a note',exact:true}).fill('Draft survives minimize');
      await minimize(request.id);await shot('controls-02-minimized');
      const before=posts.length;await restore(request.id);assert.equal(posts.length,before,'restore is not a submission');
      assert.equal((await callback(request.id)).status,'pending');
      await expanded(request.id).getByRole('button',{name:/^Question 1 of 2:/}).click();
      assert.equal(await expanded(request.id).getByRole('textbox',{name:'Answer: Choose a color',exact:true}).inputValue(),'Amber');
      await expanded(request.id).getByRole('button',{name:/^Question 2 of 2:/}).click();
      assert.equal(await expanded(request.id).getByRole('textbox',{name:'Answer: Add a note',exact:true}).inputValue(),'Draft survives minimize');
      await idle(agent);
      const response=await withResponse(page,answerMatch(agent,request.id),()=>expanded(request.id).getByRole('button',{name:'Submit answers',exact:true}).click());
      assert(response.ok());
      const row=await until(()=>callback(request.id),row=>row.status==='fulfilled','restored callback answer');
      assert.deepEqual(JSON.parse(row.response_payload),[
        {question:'Choose a color',answer:'Amber'},{question:'Add a note',answer:'Draft survives minimize'}]);
      assert(!(await pending()).some(row=>row.id===request.id));
    });
    await check('a restored ordinary request can still be explicitly refused',async()=>{
      const selected=await ordinary('UI controls refusal after restore');
      await minimize(selected.request.id);await restore(selected.request.id);await refuse(selected);
      await shot('controls-03-restored-refusal');
    });
    await check('live latest tool descriptions replace upward with ellipsis while the request stays minimized',async()=>liveLabels(false));
    await check('reduced motion shows the static latest tool fallback',async()=>liveLabels(true));
    await check('request controls lifecycle has no uncaught browser error',async()=>assert.deepEqual(errors,[]));
  }catch(error){failures.push({name:'controls setup or lifecycle',error:error.stack});}
  finally{
    try{const result=await cleanupAgents({request:context.request,baseURL:base.href,ids:owned});write('controls-cleanup.json',result);failures.push(...result.failures);}
    catch(error){failures.push({name:'owned agent cleanup',error:error.message});}
    try{await shot('controls-final');write('browser.json',{...runIdentity,checks,failures,errors,errorDiagnostics,posts,visible:await page.locator('body').innerText()});}
    catch(error){failures.push({name:'final capture',error:error.message});}
    try{await context.close();}catch(error){failures.push({name:'context close',error:error.message});}
    try{await browser.close();}catch(error){failures.push({name:'browser close',error:error.message});}
  }
  record(true);validateResults(manifest,{...runIdentity,complete:true,checks,failures,errors});
  console.log('PASS focused request controls runtime lifecycle');
})().catch(error=>{console.error(error);process.exitCode=1;});
