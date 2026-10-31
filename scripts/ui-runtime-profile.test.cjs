const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {EventEmitter} = require('node:events');
const {loadManifest,identity,runSection,validateResults,observeBrowserErrors} = require('./ui-runtime-profile.cjs');
const root = path.resolve(__dirname,'..');
const manifests = JSON.parse(execFileSync('python3',['-B','-c', `
import importlib.util,json
from pathlib import Path
s=importlib.util.spec_from_file_location('policy',Path('scripts/ui-runtime-profile.py'))
p=importlib.util.module_from_spec(s);s.loader.exec_module(p)
print(json.dumps({name:p.make_manifest(Path.cwd(),name,'a'*40,'b'*32) for name in p.PROFILES}))
`],{cwd:root,encoding:'utf8'}));
const legacyWrapper = 'legacy settings suite completes with restored owned state';
const legacyModule = 'scripts/ui-legacy-settings-runtime.cjs';
const legacyChildren = manifests.full.expected_names.filter(name => name.startsWith('legacy settings ') && name !== legacyWrapper);
function result(manifest) {
  return {...identity(manifest),complete:true,failures:[],errors:[],
    checks:manifest.expected_names.map(name=>({name,passed:true}))};
}
test('actual dispatch executes full order or skips unselected bodies entirely',async()=>{
  for (const profile of ['full','management']) {
    const calls=[];
    for (const section of ['full','management','full','configuration','full']) {
      await runSection(profile,section,async()=>calls.push(section));
    }
    assert.deepEqual(calls,profile==='full' ? ['full','management','full','configuration','full'] : ['management','configuration']);
  }
  await runSection('management','full',async()=>{throw new Error('unselected body executed');});
  await assert.rejects(runSection('unknown','management',async()=>{}));
  await assert.rejects(runSection('full','unknown',async()=>{}));
});
test('source-bound manifests reject wrong head, source bytes and unsupported profiles',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-'));
  const file=path.join(dir,'manifest.json');
  try {
    for (const profile of ['full','management']) {
      fs.writeFileSync(file,JSON.stringify(manifests[profile]));
      assert.equal(loadManifest(file,root,'a'.repeat(40)).profile,profile);
      assert.throws(()=>loadManifest(file,root,'c'.repeat(40)));
    }
    for (const mutate of [
      value=>value.profile='unknown',
      value=>value.nonce='not-a-run',
      value=>value.expected_names.pop(),
      value=>value.source_files[Object.keys(value.source_files)[0]]='0'.repeat(64),
    ]) {
      const value=structuredClone(manifests.management);mutate(value);
      fs.writeFileSync(file,JSON.stringify(value));
      assert.throws(()=>loadManifest(file,root,'a'.repeat(40)));
    }
  } finally {fs.rmSync(dir,{recursive:true});}
});
test('canonical manifests reject stale arithmetic, substituted selection and missing legacy hashes',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-'));
  const file=path.join(dir,'manifest.json');
  const controls={
    stale158:value=>value.full_count=158,
    missingLegacyHash:value=>delete value.source_files[legacyModule],
    wrongLegacyHash:value=>value.source_files[legacyModule]='0'.repeat(64),
    extraLegacyHash:value=>value.source_files['scripts/ui-legacy-settings-runtime.test.cjs']=
      require('node:crypto').createHash('sha256').update(fs.readFileSync(path.join(root,'scripts/ui-legacy-settings-runtime.test.cjs'))).digest('hex'),
    substitutedSelected:value=>value.expected_names[0]='unregistered selected check',
    shortNotSelected:value=>value.not_selected.pop(),
    substitutedNotSelected:value=>value.not_selected[0]='unregistered not-selected check',
    swappedSelection:value=>{
      [value.expected_names[0],value.not_selected[0]]=[value.not_selected[0],value.expected_names[0]];
    },
  };
  try{
    for(const [label,mutate] of Object.entries(controls)){
      const manifest=structuredClone(manifests.management);mutate(manifest);
      fs.writeFileSync(file,JSON.stringify(manifest));
      const matchingLedger=result(manifest);
      assert.throws(()=>validateResults(loadManifest(file,root,'a'.repeat(40)),matchingLedger),undefined,label);
    }
    const stale=structuredClone(manifests.full);
    stale.full_count=158;
    stale.expected_names=stale.expected_names.filter(name=>!legacyChildren.includes(name)&&name!==legacyWrapper&&!name.startsWith('legacy composer '));
    fs.writeFileSync(file,JSON.stringify(stale));
    assert.equal(stale.expected_names.length,158);
    assert.throws(()=>loadManifest(file,root,'a'.repeat(40)));
  }finally{fs.rmSync(dir,{recursive:true});}
});

function isolatedManifestLoad(file,sourceRoot=root,env={}){
  const program=`
const {loadManifest}=require(process.argv[1]);
try{
  const value=loadManifest(process.argv[2],process.argv[3],'a'.repeat(40));
  process.stdout.write(JSON.stringify({accepted:true,profile:value.profile}));
}catch(error){
  process.stdout.write(JSON.stringify({accepted:false,name:error.name,code:error.code,
    status:error.status,signal:error.signal,message:error.message.slice(0,256)}));
}
`;
  return JSON.parse(execFileSync(process.execPath,['-e',program,
    path.join(root,'scripts/ui-runtime-profile.cjs'),file,sourceRoot],
  {env:{...process.env,...env},encoding:'utf8',timeout:8000,killSignal:'SIGKILL',maxBuffer:1024*1024}));
}

test('actual canonical bridge pins isolated argv and terminating resource limits',()=>{
  const source=fs.readFileSync(path.join(root,'scripts/ui-runtime-profile.cjs'),'utf8');
  const bridge=source.slice(source.indexOf('  const canonical = JSON.parse(execFileSync('),
    source.indexOf('  assert.deepEqual(manifest, canonical,'));
  assert(bridge.includes("execFileSync('python3', ['-I', '-B', '-c', `"));
  assert(bridge.includes("root/'scripts/ui-runtime-profile.py'"));
  const literal=bridge.match(/\n  (\{cwd:[^\n]+\})\)\);/);
  assert(literal,'actual bridge options remain explicitly reviewable');
  const options=vm.runInNewContext('('+literal[1]+')',{path,root});
  assert.equal(options.cwd,root);
  assert.equal(options.shell,false);
  assert.equal(options.timeout,5000);
  assert.equal(options.killSignal,'SIGKILL');
  assert.equal(options.maxBuffer,1024*1024);
  assert.equal(options.encoding,'utf8');
});

test('isolated canonical Python ignores inherited optimization and still rejects coherent selection swaps',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-'));
  const file=path.join(dir,'manifest.json');
  try{
    fs.writeFileSync(file,JSON.stringify(manifests.management));
    assert.deepEqual(isolatedManifestLoad(file,root,{PYTHONOPTIMIZE:'2'}),{accepted:true,profile:'management'});
    const manifest=structuredClone(manifests.management);
    [manifest.expected_names[0],manifest.not_selected[0]]=[manifest.not_selected[0],manifest.expected_names[0]];
    fs.writeFileSync(file,JSON.stringify(manifest));
    assert.equal(isolatedManifestLoad(file,root,{PYTHONOPTIMIZE:'2'}).accepted,false);
  }finally{fs.rmSync(dir,{recursive:true});}
});

// Process-failure fixtures exercise the actual loader without replacing its exports.
for(const [fault,body,expected] of [
  ['spawn',null,{code:'ENOENT'}],
  ['nonzero','raise SystemExit(23)',{status:23}],
  ['signal','import os,signal;os.kill(os.getpid(),signal.SIGTERM)',{signal:'SIGTERM'}],
  ['timeout','import time;time.sleep(60)',{code:'ETIMEDOUT',signal:'SIGKILL'}],
  ['overflow',"import sys,time;sys.stdout.write('x'*(1024*1024+65536));sys.stdout.flush();time.sleep(60)",{code:'ENOBUFS',signal:'SIGKILL'}],
  ['invalid JSON',"print('{')",{name:'SyntaxError'}],
  ['invalid schema',"print('{}')",{name:'AssertionError'}],
])test('actual manifest loader fails closed on canonical subprocess '+fault,()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-process-'));
  const file=path.join(dir,'manifest.json');
  try{
    fs.writeFileSync(file,JSON.stringify(manifests.management));
    if(body!==null){
      const python=execFileSync('python3',['-I','-B','-c','import sys;print(sys.executable)'],{encoding:'utf8'}).trim();
      fs.writeFileSync(path.join(dir,'python3'),'#!'+python+' -B\n'+body+'\n',{mode:0o755});
    }
    const outcome=isolatedManifestLoad(file,root,{PATH:dir});
    assert.equal(outcome.accepted,false);
    for(const [key,value] of Object.entries(expected))assert.equal(outcome[key],value,fault+': '+key);
  }finally{fs.rmSync(dir,{recursive:true});}
});

test('actual canonical source/import failure cannot fall back to a supplied partial hash graph',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-source-'));
  const file=path.join(dir,'manifest.json');
  try{
    const manifest=structuredClone(manifests.management);
    const bytes=fs.readFileSync(path.join(root,legacyModule));
    fs.writeFileSync(path.join(dir,'entry.cjs'),bytes);
    manifest.source_files={'entry.cjs':require('node:crypto').createHash('sha256').update(bytes).digest('hex')};
    fs.writeFileSync(file,JSON.stringify(manifest));
    const outcome=isolatedManifestLoad(file,dir);
    assert.equal(outcome.accepted,false);
    assert.equal(outcome.status,1);
  }finally{fs.rmSync(dir,{recursive:true});}
});

test('full 167 and management 41 validate real rows, not successful wrapper or padded inventory',()=>{
  for (const manifest of Object.values(manifests)) validateResults(manifest,result(manifest));
  const manifest=manifests.management;
  const controls={
    missing:value=>value.checks.pop(),
    duplicate:value=>value.checks.push(value.checks[0]),
    unselected:value=>value.checks.push({name:manifest.not_selected[0],passed:true}),
    childFailed:value=>value.checks[0].passed=false,
    nonBoolean:value=>value.checks[0].passed=1,
    malformed:value=>value.checks.push(null),
    setup:value=>value.failures.push({name:'setup'}),
    cleanup:value=>value.failures.push({name:'cleanup'}),
    pageerror:value=>value.errors.push('late pageerror'),
    incomplete:value=>value.complete=false,
    stale:value=>value.nonce='c'.repeat(32),
    wrongHead:value=>value.source_head='c'.repeat(40),
    wrongProfile:value=>value.profile='full',
  };
  for (const [name,mutate] of Object.entries(controls)) {
    const value=result(manifest);mutate(value);
    assert.throws(()=>validateResults(manifest,value),undefined,name);
  }
});
test('real source graph binds five legacy children and their hashes to full only',()=>{
  assert.equal(manifests.full.expected_names.length,167);
  assert.equal(manifests.full.full_count,167);
  assert.deepEqual(manifests.full.not_selected,[]);
  assert.equal(manifests.management.expected_names.length,41);
  assert.equal(manifests.management.not_selected.length,126);
  assert.equal(legacyChildren.length,5);
  for(const name of [...legacyChildren,legacyWrapper]){
    assert(manifests.full.expected_names.includes(name));
    assert(!manifests.management.expected_names.includes(name));
    assert(manifests.management.not_selected.includes(name));
  }
  const hash=require('node:crypto').createHash('sha256').update(fs.readFileSync(path.join(root,legacyModule))).digest('hex');
  assert.equal(manifests.full.source_files[legacyModule],hash);
  assert.equal(manifests.management.source_files[legacyModule],hash);
});

test('actual legacy wrappers are full-only and precede the final global-error boundary',()=>{
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-runtime-smoke.cjs'),'utf8');
  const section=`    await runSection(profile, 'full', async () => {
      await check('legacy settings suite completes with restored owned state', async () => {
        await require('./ui-legacy-settings-runtime.cjs').runLegacySettings({context,api,check,until,baseURL:base.href});
      });
      await check('legacy composer suite completes with owned cleanup', async () => {
        await require('./ui-legacy-composer-runtime.cjs').runLegacyComposer({context,api,check,until,baseURL:base.href,awaitProcessed});
      });
    });
`;
  const start=source.indexOf(section);
  assert(start>=0 && source.indexOf(section,start+section.length)<0,'one genuine full-only wrapper');
  assert(source.slice(start+section.length).startsWith("    await check('no uncaught browser error', async () => {"));
});

test('every actual legacy child is required even when its full-only wrapper passes',()=>{
  for(const child of legacyChildren)for(const fault of ['missing','failed']){
    const actual=result(manifests.full);
    if(fault==='missing')actual.checks=actual.checks.filter(row=>row.name!==child);
    else actual.checks.find(row=>row.name===child).passed=false;
    assert.equal(actual.checks.find(row=>row.name===legacyWrapper).passed,true);
    assert.throws(()=>validateResults(manifests.full,actual),undefined,child+': '+fault);
  }
});

test('browser error observer covers secondary pages and fresh mobile/C1 contexts',async()=>{
  const browser={async newContext(){return new EventEmitter();}}, errors=[];
  observeBrowserErrors(browser,errors);
  for (let n=0;n<3;n++) {
    const context=await browser.newContext();
    for (let p=0;p<2;p++) {
      const page=new EventEmitter();context.emit('page',page);
      page.emit('pageerror',new Error(`context${n}page${p}`));
    }
  }
  assert.equal(errors.length,6);
  assert.deepEqual(errors,['context0page0','context0page1','context1page0','context1page1','context2page0','context2page1']);
});
test('actual workflow expression gives manual-focused a distinct check context',()=>{
  const workflow=fs.readFileSync(path.join(root,'.github/workflows/ui-runtime-browser.yml'),'utf8');
  const expression=workflow.match(/^    name: \$\{\{ (.+) \}\}$/m);
  assert(expression,'job context expression must remain explicitly reviewable');
  const vm=require('node:vm');
  const context=(event_name,profile)=>vm.runInNewContext(expression[1],{github:{event_name,event:{inputs:{profile}}}});
  const automatic=context('pull_request','management');
  assert.equal(context('workflow_dispatch','full'),automatic);
  assert.notEqual(context('workflow_dispatch','management'),automatic);
});

const vm = require('node:vm');
const {safeLocation,stackLocations} = require('./ui-runtime-profile.cjs');
function extracted(source, begin, end) {
  const start = source.indexOf(begin);
  assert(start >= 0 && source.indexOf(begin,start+begin.length) < 0, 'unique actual source boundary');
  const stop = source.indexOf(end,start+begin.length);
  assert(stop > start, 'complete actual source boundary');
  return source.slice(start+begin.length,stop);
}
function initializerSource(site='primary') {
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-runtime-smoke.cjs'),'utf8');
  assert(['primary','configuration'].includes(site));
  const boundaries=site==='primary'
    ? ['await context.addInitScript(','\n  let agent;']
    : ['await configurationContext.addInitScript(','\n      const configurationPage'];
  return extracted(source,...boundaries).trim().replace(/\);$/,'');
}
function lifecycleHarness({site='primary',protocol='http:',storageDenied=false}={}) {
  const raf=[], observers=[], state={working:true}, callbacks={};
  const document={body:{},querySelector:()=>null,querySelectorAll:selector=>selector.includes('[role=status]') && state.working ? [{textContent:'Working'}] : []};
  class Source {constructor(){this.listeners={};} addEventListener(type,action){this.listeners[type]=action;}}
  class Observer {constructor(action){this.action=action;observers.push(this);} observe(){} disconnect(){}}
  let monotonic=0;
  const window={EventSource:Source,addEventListener:(name,action)=>callbacks[name]=action};
  const writes=[];let storageAccesses=0;
  const globals={window,document,location:{protocol},Date:{now:()=>1000},performance:{timeOrigin:500,now:()=>++monotonic/10},
    requestAnimationFrame:action=>raf.push(action),MutationObserver:Observer};
  Object.defineProperty(globals,'localStorage',{get(){
    storageAccesses++;
    if(storageDenied)throw new Error('ordinary document storage denied');
    return {setItem:(key,value)=>writes.push([key,value])};
  }});
  vm.runInNewContext('('+initializerSource(site)+')()',globals);
  return {globals,window,raf,observers,state,writes,storageAccesses};
}
test('error diagnostics sanitize locations and retain every genuine error beyond metadata cap',async()=>{
  const errors=[],browser={async newContext(){return new EventEmitter();}};
  const diagnostic=observeBrowserErrors(browser,errors,()=>({active:['outer','actual case']}));
  for(let n=0;n<2;n++){
    const context=await browser.newContext(),page=new EventEmitter();
    page.url=()=> 'https://user:password@example.test/safe/path?query_secret#fragment_secret';
    context.emit('page',page);
    for(let index=0;index<70;index++){
      const error=new Error('genuine '+n+':'+index);
      error.stack='Error: genuine\n at task (https://user:password@example.test/code.js?query_secret#fragment_secret:4:8)';
      page.emit('pageerror',error);
    }
  }
  assert.equal(errors.length,140);assert.equal(diagnostic.total,140);
  assert.equal(diagnostic.records.length,128);assert.equal(diagnostic.dropped,12);assert.equal(diagnostic.metadataFaults,0);
  assert(diagnostic.records.every(row=>Buffer.byteLength(JSON.stringify(row))<=2048));
  assert.deepEqual(diagnostic.records[0].observedTopLevelPage,{kind:'http',origin:'https://example.test',path:'/safe/path'});
  assert.deepEqual(diagnostic.records[0].observedDuring,['outer','actual case']);
  assert.notEqual(diagnostic.records[0].pageId,diagnostic.records[70].pageId);
  assert.notEqual(diagnostic.records[0].contextId,diagnostic.records[70].contextId);
  for(const secret of ['password','query_secret','fragment_secret','user:'])assert(!JSON.stringify(diagnostic).includes(secret));
  const actual=result(manifests.management);actual.errors=errors;
  assert.throws(()=>validateResults(manifests.management,actual));
});
test('metadata getter failures and closed pages cannot discard or mask page errors',async()=>{
  for(const fault of ['page','stack','progress','message']){
    const errors=[],browser={async newContext(){return new EventEmitter();}};
    const diagnostic=observeBrowserErrors(browser,errors,()=>{if(fault==='progress')throw Error('private');return {active:[]};});
    const context=await browser.newContext(),page=new EventEmitter();
    page.url=()=>{if(fault==='page')throw Error('closed');return 'about:blank';};context.emit('page',page);
    const error=new Error('genuine');
    if(fault==='stack'||fault==='message')Object.defineProperty(error,fault,{get(){throw Error('private');}});
    assert.doesNotThrow(()=>page.emit('pageerror',error));
    assert.equal(errors.length,1);assert.equal(diagnostic.total,1);
    assert.equal(errors[0],fault==='message'?'[pageerror message unavailable]':'genuine');
    assert.equal(diagnostic.records.length+diagnostic.dropped,1);
    const actual=result(manifests.management);actual.errors=errors;assert.throws(()=>validateResults(manifests.management,actual));
  }
});
test('opaque, malformed and nested stack locations never retain payload or credentials',()=>{
  for(const url of ['data:text/html,private_body','blob:https://user:password@example.test/private_blob','file:///private_file','about:srcdoc','not a URL private_body']){
    assert(!JSON.stringify(safeLocation(url)).includes('private'));
  }
  const locations=stackLocations('Error: private_message\n at a (data:text/html,private_body:2:3)\n at b (<anonymous>:5:6)\n at c (https://user:password@example.test/code.js?private_query#private_fragment:7:8)');
  const text=JSON.stringify(locations);
  for(const secret of ['private','password','user:'])assert(!text.includes(secret));
  assert.equal(locations.frames.length,3);
  assert.deepEqual(locations.frames[2],{location:{kind:'http',origin:'https://example.test',path:'/code.js'},line:7,column:8});
});
test('both actual tutorial bootstraps skip opaque storage without skipping lifecycle initialization',()=>{
  for(const site of ['primary','configuration'])for(const protocol of ['data:','about:','blob:','file:']){
    const h=lifecycleHarness({site,protocol,storageDenied:true});
    assert.equal(h.storageAccesses,0);assert.deepEqual(h.writes,[]);
    if(site==='primary'){
      assert(h.window.lifecycle);assert.equal(typeof h.window.lifecycleStamp,'function');
      assert.equal(h.raf.length,1);assert.equal(h.window.lifecycleClock.faults,0);
    }
  }
});
test('both actual tutorial bootstraps preserve HTTP and HTTPS writes and ordinary HTTP storage failures',()=>{
  for(const site of ['primary','configuration']){
    for(const protocol of ['http:','https:']){
      const h=lifecycleHarness({site,protocol});
      assert.equal(h.storageAccesses,1);assert.equal(h.writes.length,1);
      assert.equal(h.writes[0][0],'saturn_viz_tutorial_v2');
      assert.deepEqual(JSON.parse(h.writes[0][1]),{completed:true});
      if(site==='primary')assert(h.window.lifecycle);
    }
    assert.throws(()=>lifecycleHarness({site,protocol:'http:',storageDenied:true}),/ordinary document storage denied/);
  }
});
test('independent errors remain retained and fail the actual global callback after both opaque bootstraps',async()=>{
  for(const site of ['primary','configuration']){
    lifecycleHarness({site,protocol:'data:',storageDenied:true});
    const errors=[],browser={async newContext(){return new EventEmitter();}};
    observeBrowserErrors(browser,errors);
    const context=await browser.newContext(),page=new EventEmitter();page.url=()=> 'data:text/html,fixture';
    context.emit('page',page);page.emit('pageerror',new Error('independent sentinel'));
    assert.deepEqual(errors,['independent sentinel']);
    const source=fs.readFileSync(path.join(root,'scripts/ui-production-runtime-smoke.cjs'),'utf8');
    const callback=extracted(source,"await check('no uncaught browser error',",');\n    await page.screenshot');
    const scope=vm.createContext({assert,globalErrorBoundaryCount:null});
    scope.errors=vm.runInContext(JSON.stringify(errors),scope);
    await assert.rejects(vm.runInContext('('+callback+')',scope)());
    assert.equal(scope.globalErrorBoundaryCount,1);
  }
});
test('actual SSE, deduped frame and mutation callbacks share one observation sequence',()=>{
  const h=lifecycleHarness();h.window.lifecycle.sampling=true;
  h.raf.shift()();const frame=h.window.lifecycle.frames[0];
  h.raf.shift()();assert.equal(h.window.lifecycle.frames.length,1);
  const events=new h.window.EventSource();events.listeners['agent.status_changed']({data:JSON.stringify({id:'subject',status:'idle'})});
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-next16-conversation-runtime.cjs'),'utf8');
  const mutation=extracted(source,'await page.evaluate(() => {\n        window.next16StatusMutations = [];','\n      const followup = await send(MARKER.followup');
  vm.runInNewContext('(() => {\nwindow.next16StatusMutations = [];'+mutation.trim().replace(/\);$/,'')+')()',h.globals);
  h.observers[0].action();
  const seen=[frame.diagnostic,h.window.lifecycle.events[0].diagnostic,...h.window.next16StatusMutations.map(row=>row.diagnostic)];
  assert.deepEqual(seen.map(row=>row.sequence),[1,2,3,4]);
  assert(seen.every((row,index)=>index===0||row.monotonicMs>seen[index-1].monotonicMs));
  assert.equal(frame.at,h.window.lifecycle.events[0].at);
  assert.equal(h.window.lifecycleClock.timeOrigin,500);
});
function actualPairing(frames,status,mutations=frames) {
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-next16-conversation-runtime.cjs'),'utf8');
  const body=extracted(source,'      const statusBefore =','      let diagnosticFailure =');
  return vm.runInNewContext('(()=>{const statusBefore ='+body+'return {statusBefore,frameStream,mutationStream};})()',{frames,status,mutations,Set,Math});
}
test('actual strict Working predicate still fails a same-millisecond tie',()=>{
  const h=lifecycleHarness();h.window.lifecycle.sampling=true;h.raf.shift()();
  const events=new h.window.EventSource();events.listeners['agent.status_changed']({data:JSON.stringify({id:'subject',status:'idle'})});
  const frames=[{at:1000,working:true,diagnostic:h.window.lifecycle.frames[0].diagnostic}];
  const status=[{at:999,status:'executing'},{at:1000,status:'idle',diagnostic:h.window.lifecycle.events[0].diagnostic}];
  const {statusBefore}=actualPairing(frames,status);
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-next16-conversation-runtime.cjs'),'utf8');
  const begin="      assert.equal(frames.filter(frame => frame.working && statusBefore(frame.at)?.status !== 'executing').length, 0,";
  const assertion=begin+extracted(source,begin,'\n      assert(transitions.length');
  assert(frames[0].diagnostic.sequence<status[1].diagnostic.sequence);
  assert.throws(()=>vm.runInNewContext(assertion,{assert,frames,statusBefore}),/no frame shows Working/);
});
test('actual same-polarity matching preserves the 250ms boundary for both streams',()=>{
  for(const delta of [250,251]){
    const frames=[{at:0,working:false},{at:10+delta,working:true}],status=[{at:0,status:'idle'},{at:10,status:'executing'}];
    const paired=actualPairing(frames,status);
    assert.equal(paired.frameStream.unmatched.length,delta===250?0:1);
    assert.equal(paired.mutationStream.unmatched.length,delta===250?0:1);
  }
});
test('actual workflow permits standalone proof after completed red without implicit success',()=>{
  const source=fs.readFileSync(path.join(root,'.github/workflows/ui-runtime-browser.yml'),'utf8');
  const completion=source.match(/id: full_completed\n        if: \$\{\{ (.+) \}\}/)[1];
  const management=source.match(/name: Prove standalone management profile without rebuilding\n        if: \$\{\{ (.+) \}\}/)[1];
  function evaluate(expression,outcome,eligible,cancelled=false,profile='full',verify='true'){
    return vm.runInNewContext(expression,{cancelled:()=>cancelled,steps:{profile:{outputs:{profile,verify_management:verify}},primary:{outcome},full_completed:{outputs:{eligible}}}});
  }
  for(const outcome of ['success','failure']){
    assert.equal(evaluate(completion,outcome,'true'),true);
    assert.equal(evaluate(management,outcome,'true'),true);
  }
  for(const outcome of ['skipped','cancelled'])assert.equal(evaluate(completion,outcome,''),false);
  for(const expression of [completion,management]){
    assert.equal(evaluate(expression,'success','true',true),false);
    assert.equal(evaluate(expression,'success','true',false,'management'),false);
    assert.equal(evaluate(expression,'success','true',false,'full','false'),false);
  }
  assert.equal(evaluate(management,'failure',''),false);
});
test('actual trace reset and original seed preserve the document sequence',async()=>{
  const h=lifecycleHarness();h.window.lifecycle.sampling=true;h.raf.shift()();
  const events=new h.window.EventSource();events.listeners['agent.status_changed']({data:JSON.stringify({id:'subject',status:'executing'})});
  const seededStatus=h.window.lifecycle.events[0],sequence=seededStatus.diagnostic.sequence;
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-next16-conversation-runtime.cjs'),'utf8');
  const traceSource=extracted(source,'  const trace = {','\n\n  try {\n    await check(\'next16 legacy');
  const globals={...h.globals,assert,page:{evaluate:async(action,value)=>action(value)}};
  const trace=vm.runInNewContext('({'+traceSource.trim().replace(/;$/,'')+')',globals);
  await trace.start();
  const seed=extracted(source,'      await trace.start();\n','\n      const priorityBox =');
  await vm.runInNewContext('(async()=>{'+seed+'})()',{...globals,seededStatus});
  assert.equal(h.window.lifecycle.events[0].diagnostic.sequence,sequence);
  h.raf.shift()();assert(h.window.lifecycle.frames[0].diagnostic.sequence>sequence);
  const captured=await trace.stop();assert.equal(captured.diagnosticClock.timeOrigin,500);
});
test('diagnostic clock faults cannot stop the actual frame and SSE observations',()=>{
  const h=lifecycleHarness();h.window.lifecycle.sampling=true;
  h.globals.performance.now=()=>{throw Error('diagnostic clock unavailable');};
  assert.doesNotThrow(()=>h.raf.shift()());
  const events=new h.window.EventSource();
  assert.doesNotThrow(()=>events.listeners['agent.status_changed']({data:JSON.stringify({id:'subject',status:'idle'})}));
  assert.equal(h.window.lifecycle.frames[0].diagnostic.monotonicMs,null);
  assert.equal(h.window.lifecycle.events[0].status,'idle');assert.equal(h.window.lifecycleClock.faults,2);
});

test('oversize valid-userinfo URLs are rejected before parsing truncated credentials',()=>{
  const value='https://SECRET'+ 'a'.repeat(9000)+'@example.test/path';
  assert.equal(new URL(value).hostname,'example.test');
  assert.deepEqual(safeLocation(value),{kind:'unknown'});
  assert(!JSON.stringify(safeLocation(value)).includes('SECRET'));
});
test('stack truncation discards a cut-mid-URL final line',()=>{
  const complete='Error: message\n at retained (https://example.test/ok.js:1:2)\n';
  const partial=complete+' at partial (https://SECRET';
  const prefix=partial+'a'.repeat(8192-partial.length-6)+':12:34';
  assert.equal(prefix.length,8192);
  const value=prefix+'@example.test/actual.js:3:4)\n at later (https://example.test/later.js:5:6)';
  const actual=stackLocations(value);
  assert.equal(actual.truncated,true);
  assert.deepEqual(actual.frames,[{location:{kind:'http',origin:'https://example.test',path:'/ok.js'},line:1,column:2}]);
  assert(!JSON.stringify(actual).includes('SECRET'));
});

test('actual global-error callback freezes the append-only count before unchanged assertion and await',async()=>{
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-runtime-smoke.cjs'),'utf8');
  const callback=extracted(source,"await check('no uncaught browser error',",');\n    await page.screenshot');
  const screenshot='await page.screenshot'+extracted(source,');\n    await page.screenshot','\n  } catch (error) {');
  for(const initiallyFaulted of [true,false]){
    const order=[],globals={path,output:'/unused',assert:{deepEqual(...args){order.push('assert');return assert.deepEqual(...args);}}};
    const context=vm.createContext(globals),errors=vm.runInContext(initiallyFaulted?'["A"]':'[]',context);
    globals.errors=errors;let boundary=null;
    Object.defineProperty(globals,'globalErrorBoundaryCount',{get:()=>boundary,set:value=>{order.push('boundary');boundary=value;},configurable:true});
    globals.page={async screenshot(){order.push('screenshot');errors.push('B');}};
    const action=vm.runInContext('('+callback+')',context);
    if(initiallyFaulted)await assert.rejects(action());else await action();
    await vm.runInContext('(async()=>{'+screenshot+'})()',context);
    assert.equal(boundary,initiallyFaulted?1:0);
    assert.deepEqual(order,['boundary','assert','screenshot']);
    assert.equal(errors.length,initiallyFaulted?2:1);
  }
});

function scrollInitializerHarness({protocol='http:',failure=null,empty=false,operations=[],store}={}) {
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-scroll-loadout-runtime.cjs'),'utf8');
  const initializer=extracted(source,'await isolated.addInitScript(','\n  const view=').trim().replace(/\);$/,'');
  const initial={theme:'dark',typewriter_enabled:true,nested:{preserve:true},unrelated:7};
  store??=new Map([['saturn_settings_ui',failure==='parse'?'{':JSON.stringify(initial)],
    ['saturn_ui_sidebar_collapsed','false'],['unrelated_key','unchanged']]);
  if(empty)store.delete('saturn_settings_ui');
  const globals={location:{protocol}};let accesses=0;
  Object.defineProperty(globals,'localStorage',{get(){
    accesses++;
    if(failure==='property')throw Error('ordinary HTTP property denial');
    return {
      getItem(key){operations.push(['getItem',key]);if(failure==='read')throw Error('ordinary HTTP read denial');return store.get(key)??null;},
      setItem(key,value){
        operations.push(['setItem',key,value]);
        if(failure==='settings-write'&&key==='saturn_settings_ui')throw Error('ordinary HTTP settings-write denial');
        if(failure==='sidebar-write'&&key==='saturn_ui_sidebar_collapsed')throw Error('ordinary HTTP sidebar-write denial');
        store.set(key,String(value));
      },
    };
  }});
  vm.runInNewContext('('+initializer+')()',globals);
  return {initial,store,operations,accesses};
}
test('actual scroll initializer makes no opaque storage access or preference changes',()=>{
  for(const protocol of ['data:','about:','blob:','file:']){
    const h=scrollInitializerHarness({protocol,failure:'property'});
    assert.equal(h.accesses,0);assert.deepEqual(h.operations,[]);
    assert.deepEqual(JSON.parse(h.store.get('saturn_settings_ui')),h.initial);
    assert.equal(h.store.get('saturn_ui_sidebar_collapsed'),'false');
    assert.equal(h.store.get('unrelated_key'),'unchanged');
  }
});
test('actual scroll initializer preserves HTTP and HTTPS ordered settings and sidebar effects',()=>{
  for(const protocol of ['http:','https:'])for(const empty of [false,true]){
    const h=scrollInitializerHarness({protocol,empty});
    assert.equal(h.accesses,3);
    assert.deepEqual(h.operations.map(row=>row.slice(0,2)),[
      ['getItem','saturn_settings_ui'],['setItem','saturn_settings_ui'],['setItem','saturn_ui_sidebar_collapsed'],
    ]);
    assert.deepEqual(JSON.parse(h.store.get('saturn_settings_ui')),empty?{typewriter_enabled:false}:{...h.initial,typewriter_enabled:false});
    assert.equal(h.store.get('saturn_ui_sidebar_collapsed'),'true');
    assert.equal(h.store.get('unrelated_key'),'unchanged');
  }
});
test('actual scroll initializer propagates ordinary HTTP property, read, both writes and parse failures',()=>{
  for(const failure of ['property','read','settings-write','sidebar-write','parse']){
    const operations=[];
    assert.throws(()=>scrollInitializerHarness({failure,operations}),error=>
      failure==='parse'?error.name==='SyntaxError':error.message===`ordinary HTTP ${failure} denial`);
    const expected=failure==='property'?[]:failure==='read'||failure==='parse'?
      [['getItem','saturn_settings_ui']]:failure==='settings-write'?
      [['getItem','saturn_settings_ui'],['setItem','saturn_settings_ui']]:
      [['getItem','saturn_settings_ui'],['setItem','saturn_settings_ui'],['setItem','saturn_ui_sidebar_collapsed']];
    assert.deepEqual(operations.map(row=>row.slice(0,2)),expected);
  }
});
test('independent error after actual opaque scroll initializer still fails the actual global assertion',async()=>{
  scrollInitializerHarness({protocol:'data:',failure:'property'});
  const errors=[],browser={async newContext(){return new EventEmitter();}};
  const diagnostic=observeBrowserErrors(browser,errors,()=>({active:['scroll sentinel']}));
  const context=await browser.newContext(),page=new EventEmitter();page.url=()=> 'data:text/html,fixture';
  context.emit('page',page);page.emit('pageerror',new Error('independent scroll sentinel'));
  assert.deepEqual(errors,['independent scroll sentinel']);
  assert.equal(diagnostic.total,1);assert.equal(diagnostic.records.length,1);
  assert.equal(diagnostic.dropped,0);assert.equal(diagnostic.metadataFaults,0);
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-runtime-smoke.cjs'),'utf8');
  const callback=extracted(source,"await check('no uncaught browser error',",');\n    await page.screenshot');
  const scope=vm.createContext({assert,globalErrorBoundaryCount:null});scope.errors=vm.runInContext(JSON.stringify(errors),scope);
  await assert.rejects(vm.runInContext('('+callback+')',scope)());
  assert.equal(scope.globalErrorBoundaryCount,1);
});
