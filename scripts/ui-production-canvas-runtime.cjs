// Manual real-runtime diagnostic: the built client served at /c/{id}/ by the
// canvas supervisor behind Caddy. Only the model provider is scripted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const {execFileSync} = require('node:child_process');
const {chromium} = require('playwright-core');
const {loadManifest, identity, validateResults, observeBrowserErrors} = require('./ui-runtime-profile.cjs');
const {withResponse} = require('./ui-observe-response.cjs');
const root = path.resolve(__dirname, '..');
const manifest = loadManifest(process.env.UI_RUNTIME_MANIFEST, root,
  execFileSync('git', ['rev-parse','HEAD'], {cwd:root, encoding:'utf8'}).trim());
assert.equal(manifest.profile, 'canvas');
const base = new URL(process.env.UI_RUNTIME_URL);
assert.equal(base.hostname, '127.0.0.1', 'owned disposable loopback only');
const container = process.env.UI_RUNTIME_PROVIDER_CONTAINER;
assert.match(container, /^saturn-ui-regression-[a-f0-9]{12}$/);
const output = path.resolve(process.env.UI_RUNTIME_EVIDENCE);
const chat = 'UI lifecycle canvas chat.';
const reply = 'Runtime reply retained for: ' + chat;
const row = id => `.ui-shell-agent-row[data-agent-id="${id}"]`;
const notMember = 'You are not a member of this canvas; ask a member for an invite link';
// A saved position only this canvas's viz server holds; its Welcome frame proves the socket's far end.
const marker = 'ui-canvas-marker-' + crypto.randomBytes(6).toString('hex');
// Sign-in status probes for provider logins this open-auth runtime is built
// without: they 404 on every canvas, the root included.
const UNBUILT = new Set(['auth/codex/status', 'auth/claude/status']);
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(read, predicate, label, timeout=30000) {
  const end = Date.now() + timeout;
  do { const value = await read(); if (predicate(value)) return value; await sleep(100); } while (Date.now() < end);
  throw new Error('Timed out: ' + label);
}
// Everything one page asked of the server: HTTP by path, sockets with their frames.
function observe(page) {
  const seen = {requests:[], responses:[], sockets:[], console:[]};
  page.on('request', request => {
    const url = new URL(request.url());
    if (url.origin === base.origin) seen.requests.push({path:url.pathname, type:request.resourceType(), method:request.method()});
  });
  page.on('response', response => {
    const url = new URL(response.url());
    if (url.origin === base.origin) seen.responses.push({path:url.pathname, status:response.status(), type:response.request().resourceType()});
  });
  page.on('websocket', socket => {
    const row = {path:new URL(socket.url()).pathname, frames:[], closed:false};
    seen.sockets.push(row);
    socket.on('framereceived', frame => { if (typeof frame.payload === 'string') row.frames.push(frame.payload.slice(0, 20000)); });
    socket.on('close', () => { row.closed = true; });
  });
  page.on('console', message => {
    if (message.type() !== 'error') return;
    let source = '';
    try { source = new URL(message.location().url).pathname; } catch {}
    seen.console.push({text:message.text().slice(0, 500), source});
  });
  return seen;
}
function welcome(socket) {
  for (const frame of socket.frames) {
    try { const value = JSON.parse(frame); if (value.type === 'welcome') return value; } catch {}
  }
  return null;
}
(async () => {
  const checks=[], failures=[], errors=[], pages={};
  const runIdentity=identity(manifest);
  const write=(name,value)=>fs.writeFileSync(path.join(output,name),JSON.stringify(value,null,2));
  const record=complete=>write('check-results.json',{...runIdentity,complete,checks,failures,errors});
  assert(!fs.existsSync(path.join(output,'check-results.json')),'fresh output required');
  const browser=await chromium.launch({headless:true,
    ...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})});
  const errorDiagnostics=observeBrowserErrors(browser,errors);
  const contextOptions={viewport:{width:1440,height:900},recordVideo:{dir:output,size:{width:1440,height:900}}};
  const context=await browser.newContext(contextOptions);
  const tutorialDone=()=>{
    if(location.protocol==='http:'||location.protocol==='https:')
      localStorage.setItem('saturn_viz_tutorial_v2',JSON.stringify({completed:true}));
  };
  await context.addInitScript(tutorialDone);
  const fetch=async(request,prefix,method,endpoint,data)=>{
    const response=await request.fetch(new URL(prefix+'/api/v1/'+endpoint,base).href,{method,data,headers:{Origin:base.origin}});
    return {status:response.status(),body:await response.text()};
  };
  const api=async(prefix,method,endpoint,data,request=context.request)=>{
    const {status,body}=await fetch(request,prefix,method,endpoint,data);
    assert(status>=200&&status<300,`${method} ${prefix}/api/v1/${endpoint}: ${status} ${body.slice(0,500)}`);
    return status===204||!body?null:JSON.parse(body);
  };
  const shot=(page,name)=>page.screenshot({path:path.join(output,name+'.png'),fullPage:true});
  const check=async(name,action)=>{
    try{await action();checks.push({name,passed:true});console.log('PASS '+name);}
    catch(error){checks.push({name,passed:false,error:error.message});failures.push({name,error:error.stack});}
    finally{record(false);}
  };
  const open=async(page,pathname)=>{
    const url=new URL(pathname,base);url.searchParams.set('ui-production','1');
    const response=await page.goto(url.href);
    assert.equal(response.status(),200,'the SPA at '+pathname);
    await page.locator('[data-production-ui="opt-in"]').waitFor({timeout:60000});
  };
  // The page reached the API, the event stream and the socket at `prefix`, and nowhere else.
  const stayedAt=async(seen,prefix)=>{
    const api=prefix+'/api/v1/';
    await until(()=>seen.responses,rows=>rows.some(row=>row.path===api+'me'&&row.status===200),prefix+' /me');
    await until(()=>seen.responses,rows=>rows.some(row=>row.path===api+'events'&&row.status===200),prefix+' event stream');
    const socket=await until(()=>seen.sockets.find(row=>row.path===prefix+'/ws'&&welcome(row)),Boolean,prefix+' socket welcome');
    const dynamic=seen.requests.filter(row=>/^\/(api\/|ws$|webhooks\/)|^\/c\/[^/]+\/(api\/|ws$|webhooks\/)/.test(row.path));
    const strays=dynamic.filter(row=>!(row.path.startsWith(api)||row.path===prefix+'/ws'));
    assert.deepEqual(strays,[],'requests left '+(prefix||'the root canvas'));
    assert(dynamic.length>2,'the client made its own API calls');
    assert(!seen.sockets.some(row=>row.path!==prefix+'/ws'),'a socket outside '+(prefix||'the root'));
    const unbuilt=row=>row.status===404&&row.path.startsWith(api)&&UNBUILT.has(row.path.slice(api.length));
    const failed=seen.responses.filter(row=>row.status>=400&&!unbuilt(row));
    assert.deepEqual(failed,[],'failed responses');
    const expected=new Set(seen.responses.filter(unbuilt).map(row=>row.path));
    const logged=seen.console.filter(row=>!(expected.has(row.source)&&row.text.includes('404')));
    assert.deepEqual(logged,[],'console errors');
    return welcome(socket);
  };
  let canvas, agent;
  try{
    await api('','POST','operator/session',{token:process.env.UI_RUNTIME_OPERATOR_TOKEN});
    await api('','POST','login',{display_name:'UI canvas tester',existing:true});
    await api('','POST','provider-keys',{provider:'moonshot',value:'ui-regression-non-production-gate-key'});
    canvas=(await api('','POST','canvases',{name:'ui-canvas'})).id;
    assert.match(canvas,/^[A-Za-z0-9_-]{1,64}$/);
    const prefix='/c/'+canvas;
    // Ready once the supervisor routes to it: 404 or 503 until then.
    await until(()=>fetch(context.request,prefix,'POST','operator/session',{token:process.env.UI_RUNTIME_OPERATOR_TOKEN}),
      row=>row.status>=200&&row.status<300,'canvas ready',120000);
    await api(prefix,'POST','provider-keys',{provider:'moonshot',value:'ui-regression-non-production-gate-key'});
    execFileSync('docker',['exec',container,'/usr/bin/python3','-c',
      'import sqlite3,sys\nwith sqlite3.connect(sys.argv[1]) as db:\n'+
      "    db.execute(\"INSERT INTO positions (canvas_id, node_id, x, y) VALUES ('default', ?, 1, 2)\", (sys.argv[2],))",
      `/data/canvases/${canvas}/state/viz.db`,marker],{encoding:'utf8',timeout:30000});
    write('canvas.json',{canvas,marker});

    const page=await context.newPage();pages.canvas=observe(page);
    await check('the built client boots at its canvas path and keeps API, events and socket there',async()=>{
      await open(page,prefix+'/');
      assert(pages.canvas.responses.some(row=>row.path.endsWith('.wasm')&&row.status===200),'the client wasm loaded');
      const hello=await stayedAt(pages.canvas,prefix);
      assert(hello.positions.some(row=>row.node_id===marker),'the socket reached this canvas\'s viz server');
      await shot(page,'canvas-01-boot');
    });
    await check('a chat started at the canvas path runs in that canvas only',async()=>{
      await page.getByRole('button',{name:'New chat',exact:true}).click();
      await page.locator('.cv-composer-text').fill(chat);
      const created=await withResponse(page,response=>response.request().method()==='POST'&&
        new URL(response.url()).pathname===prefix+'/api/v1/agents',()=>page.locator('.cv-composer-text').press('Enter'));
      agent=(await created.json()).id;
      assert(agent,'the canvas created the agent');
      await until(()=>page.locator('.cv-transcript').innerText(),text=>text.includes(reply),'reply through the canvas event stream',60000);
      await page.locator(row(agent)).first().waitFor({timeout:30000});
      assert.equal((await api(prefix,'GET','agents/'+agent)).id,agent);
      assert.equal((await fetch(context.request,'','GET','agents/'+agent)).status,404,'the root canvas resolves the agent');
      assert(!JSON.stringify(await api('','GET','agents')).includes(agent),'the root canvas lists the agent');
      assert(!pages.canvas.requests.some(row=>row.path==='/api/v1/agents'),'the chat was created at the root');
      await shot(page,'canvas-02-chat');
    });
    await check('the root canvas still boots on root paths and never sees the canvas chat',async()=>{
      // Control: the root page's agent list has loaded once this root agent shows.
      const control=(await api('','POST','agents',{title:'UI canvas root control'})).id;
      const rootPage=await context.newPage();pages.root=observe(rootPage);
      await open(rootPage,'/');
      await rootPage.locator(row(control)).first().waitFor({timeout:30000});
      const hello=await stayedAt(pages.root,'');
      assert(!hello.positions.some(row=>row.node_id===marker),'the root socket reached the canvas viz server');
      assert(!pages.root.requests.some(row=>row.path.startsWith('/c/')),'the root page called a canvas');
      if(agent)assert.equal(await rootPage.locator(row(agent)).count(),0,'the canvas chat is listed on the root canvas');
      assert(!(await rootPage.locator('body').innerText()).includes(chat),'the canvas chat shows on the root canvas');
      if(agent)assert(!JSON.stringify(await api('','GET','agents')).includes(agent));
      await shot(rootPage,'canvas-03-root');
      await rootPage.close();
    });
    await check('a signed-in non-member sees the not-member message',async()=>{
      const strangerContext=await browser.newContext(contextOptions);
      try{
        await strangerContext.addInitScript(tutorialDone);
        // Launcher-authorized on both paths, signed in, and never invited.
        const operator={token:process.env.UI_RUNTIME_OPERATOR_TOKEN};
        await api('','POST','operator/session',operator,strangerContext.request);
        await api('','POST','login',{display_name:'UI canvas stranger'},strangerContext.request);
        await api(prefix,'POST','operator/session',operator,strangerContext.request);
        assert.equal((await fetch(strangerContext.request,'','GET','me')).status,200,'the stranger is signed in');
        const stranger=await strangerContext.newPage();pages.stranger=observe(stranger);
        const url=new URL(prefix+'/',base);url.searchParams.set('ui-production','1');
        await stranger.goto(url.href);
        await stranger.getByText(notMember).waitFor({timeout:60000});
        const denied=await fetch(strangerContext.request,prefix,'GET','me');
        assert.equal(denied.status,403);assert.equal(JSON.parse(denied.body).error,'not_canvas_member');
        assert(pages.stranger.responses.some(row=>row.path===prefix+'/api/v1/me'&&row.status===403),'the client asked its canvas');
        assert.equal(await stranger.locator('[data-production-ui="opt-in"]').count(),0,'the app opened for a non-member');
        assert(!(await stranger.locator('body').innerText()).includes(chat));
        await shot(stranger,'canvas-04-not-member');
      } finally { await strangerContext.close(); }
    });
    await check('canvas client lifecycle has no uncaught browser error',async()=>assert.deepEqual(errors,[]));
  }catch(error){failures.push({name:'canvas setup or lifecycle',error:error.stack});}
  finally{
    try{write('browser.json',{...runIdentity,checks,failures,errors,errorDiagnostics,canvas,agent,pages});}
    catch(error){failures.push({name:'final capture',error:error.message});}
    try{await context.close();}catch(error){failures.push({name:'context close',error:error.message});}
    try{await browser.close();}catch(error){failures.push({name:'browser close',error:error.message});}
  }
  record(true);validateResults(manifest,{...runIdentity,complete:true,checks,failures,errors});
  console.log('PASS canvas client runtime lifecycle');
})().catch(error=>{console.error(error);process.exitCode=1;});
