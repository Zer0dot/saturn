const {test} = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const vm = require('node:vm');
const {execFileSync} = require('node:child_process');
const {EventEmitter} = require('node:events');
const {loadManifest,identity,validateResults,observeBrowserErrors,safeLocation,stackLocations} = require('./ui-runtime-profile.cjs');
const root = path.resolve(__dirname,'..');
const entry = 'scripts/ui-production-next16-management-runtime.cjs';
function makeManifest(profile='management') { return JSON.parse(execFileSync('python3',['-I','-B','-c', `
import importlib.util,json,sys
from pathlib import Path
s=importlib.util.spec_from_file_location('policy',Path('scripts/ui-runtime-profile.py'))
p=importlib.util.module_from_spec(s);s.loader.exec_module(p)
print(json.dumps(p.make_manifest(Path.cwd(),sys.argv[1],'a'*40,'b'*32)))
`,profile],{cwd:root,encoding:'utf8'})); }
const manifest = makeManifest();
function result(manifest) {
  return {...identity(manifest),complete:true,failures:[],errors:[],
    checks:manifest.expected_names.map(name=>({name,passed:true}))};
}
test('source-bound management manifests reject wrong identities, source bytes and profiles',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-'));
  const file=path.join(dir,'manifest.json');
  try {
    fs.writeFileSync(file,JSON.stringify(manifest));
    assert.equal(loadManifest(file,root,'a'.repeat(40)).profile,'management');
    assert.equal(manifest.expected_names.length,41);
    assert.throws(()=>loadManifest(file,root,'c'.repeat(40)));
    for (const mutate of [
      value=>value.profile='full',
      value=>value.profile='unknown',
      value=>value.schema=true,
      value=>value.nonce='not-a-run',
      value=>value.expected_names.pop(),
      value=>value.expected_names[0]=value.expected_names[1],
      value=>value.source_files[entry]='0'.repeat(64),
      value=>value.source_files['../escape.cjs']='0'.repeat(64),
    ]) {
      const value=structuredClone(manifest);mutate(value);
      fs.writeFileSync(file,JSON.stringify(value));
      assert.throws(()=>loadManifest(file,root,'a'.repeat(40)));
    }
  } finally {fs.rmSync(dir,{recursive:true});}
});
test('Ask manifest admits only its five checks and cannot reuse management results',()=>{
  const asks=makeManifest('asks'), dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-ask-profile-'));
  const file=path.join(dir,'manifest.json');
  try {
    fs.writeFileSync(file,JSON.stringify(asks));
    assert.equal(loadManifest(file,root,'a'.repeat(40)).profile,'asks');
    assert.equal(asks.expected_names.length,5);
    validateResults(asks,result(asks));
    assert.throws(()=>validateResults(asks,result(manifest)));
    asks.expected_names[0]='substituted check';
    fs.writeFileSync(file,JSON.stringify(asks));
    assert.throws(()=>loadManifest(file,root,'a'.repeat(40)));
  } finally {fs.rmSync(dir,{recursive:true});}
});
test('controls manifest requires its six actual outcomes and the observation helper hash',()=>{
  const controls=makeManifest('controls'), dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-controls-profile-'));
  const file=path.join(dir,'manifest.json');
  try{
    fs.writeFileSync(file,JSON.stringify(controls));
    assert.equal(loadManifest(file,root,'a'.repeat(40)).profile,'controls');
    assert.equal(controls.expected_names.length,6);
    assert(controls.source_files['scripts/ui-controls-observation.cjs']);
    validateResults(controls,result(controls));
    for(const other of [manifest,makeManifest('asks')])assert.throws(()=>validateResults(controls,result(other)));
    for(const change of [value=>value.checks.pop(),value=>value.checks[0].passed=false,
      value=>value.checks[0].name='unregistered controls check']){
      const ledger=result(controls);change(ledger);assert.throws(()=>validateResults(controls,ledger));
    }
    delete controls.source_files['scripts/ui-controls-observation.cjs'];
    fs.writeFileSync(file,JSON.stringify(controls));assert.throws(()=>loadManifest(file,root,'a'.repeat(40)));
  }finally{fs.rmSync(dir,{recursive:true});}
});
test('canvas manifest requires its five actual outcomes and cannot reuse other profiles',()=>{
  const canvas=makeManifest('canvas'), dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-canvas-profile-'));
  const file=path.join(dir,'manifest.json');
  try{
    fs.writeFileSync(file,JSON.stringify(canvas));
    assert.equal(loadManifest(file,root,'a'.repeat(40)).profile,'canvas');
    assert.equal(canvas.expected_names.length,5);
    assert(canvas.source_files['scripts/ui-production-canvas-runtime.cjs']);
    validateResults(canvas,result(canvas));
    for(const other of [manifest,makeManifest('asks'),makeManifest('controls')])assert.throws(()=>validateResults(canvas,result(other)));
    for(const change of [value=>value.checks.pop(),value=>value.checks[0].passed=false,
      value=>value.checks[0].name='unregistered canvas check']){
      const ledger=result(canvas);change(ledger);assert.throws(()=>validateResults(canvas,ledger));
    }
    canvas.source_files['scripts/ui-production-canvas-runtime.cjs']='0'.repeat(64);
    fs.writeFileSync(file,JSON.stringify(canvas));assert.throws(()=>loadManifest(file,root,'a'.repeat(40)));
  }finally{fs.rmSync(dir,{recursive:true});}
});
test('canonical manifests reject name substitutions and incomplete or extended hash graphs',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-'));
  const file=path.join(dir,'manifest.json');
  const controls={
    missingHash:value=>delete value.source_files[entry],
    wrongHash:value=>value.source_files[entry]='0'.repeat(64),
    extraHash:value=>value.source_files['scripts/ui-runtime-profile.test.cjs']=
      require('node:crypto').createHash('sha256').update(fs.readFileSync(__filename)).digest('hex'),
    substitutedName:value=>value.expected_names[0]='unregistered check',
    extraField:value=>value.unregistered=true,
  };
  try{
    for(const [label,mutate] of Object.entries(controls)){
      const changed=structuredClone(manifest);mutate(changed);
      fs.writeFileSync(file,JSON.stringify(changed));
      const matchingLedger=result(changed);
      assert.throws(()=>validateResults(loadManifest(file,root,'a'.repeat(40)),matchingLedger),undefined,label);
    }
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

test('isolated canonical Python ignores inherited optimization and still rejects coherent name substitutions',()=>{
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'ui-profile-'));
  const file=path.join(dir,'manifest.json');
  try{
    fs.writeFileSync(file,JSON.stringify(manifest));
    assert.deepEqual(isolatedManifestLoad(file,root,{PYTHONOPTIMIZE:'2'}),{accepted:true,profile:'management'});
    const changed=structuredClone(manifest);
    changed.expected_names[0]='unregistered check';
    fs.writeFileSync(file,JSON.stringify(changed));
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
    fs.writeFileSync(file,JSON.stringify(manifest));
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
    const changed=structuredClone(manifest);
    const bytes=fs.readFileSync(path.join(root,entry));
    fs.writeFileSync(path.join(dir,'entry.cjs'),bytes);
    changed.source_files={'entry.cjs':require('node:crypto').createHash('sha256').update(bytes).digest('hex')};
    fs.writeFileSync(file,JSON.stringify(changed));
    const outcome=isolatedManifestLoad(file,dir);
    assert.equal(outcome.accepted,false);
    assert.equal(outcome.status,1);
  }finally{fs.rmSync(dir,{recursive:true});}
});

test('management 41 validates actual rows, not successful wrappers or padded inventory',()=>{
  validateResults(manifest,result(manifest));
  const controls={
    missing:value=>value.checks.pop(),
    duplicate:value=>value.checks.push(value.checks[0]),
    unexpected:value=>value.checks.push({name:'unregistered check',passed:true}),
    childFailed:value=>value.checks[0].passed=false,
    retainedError:value=>value.checks[0].error='failed but marked passing',
    nonBoolean:value=>value.checks[0].passed=1,
    malformed:value=>value.checks.push(null),
    missingChecks:value=>value.checks=null,
    setup:value=>value.failures.push({name:'setup'}),
    cleanup:value=>value.failures.push({name:'cleanup'}),
    pageerror:value=>value.errors.push('late pageerror'),
    incomplete:value=>value.complete=false,
    stale:value=>value.nonce='c'.repeat(32),
    wrongHead:value=>value.source_head='c'.repeat(40),
    wrongProfile:value=>value.profile='unknown',
    wrongSchema:value=>value.schema=true,
  };
  for (const [name,mutate] of Object.entries(controls)) {
    const value=result(manifest);mutate(value);
    assert.throws(()=>validateResults(manifest,value),undefined,name);
  }
  const children=manifest.expected_names.filter(name=>
    name!=='next16 management restores owned fixtures and the host route' &&
    name!=='C1 configuration suite completes independently');
  for(const child of children)for(const fault of ['missing','failed']){
    const value=result(manifest);
    if(fault==='missing')value.checks=value.checks.filter(row=>row.name!==child);
    else value.checks.find(row=>row.name===child).passed=false;
    assert.throws(()=>validateResults(manifest,value),undefined,child+': '+fault);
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
function extracted(source, begin, end) {
  const start = source.indexOf(begin);
  assert(start >= 0 && source.indexOf(begin,start+begin.length) < 0, 'unique actual source boundary');
  const stop = source.indexOf(end,start+begin.length);
  assert(stop > start, 'complete actual source boundary');
  return source.slice(start+begin.length,stop);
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
  const actual=result(manifest);actual.errors=errors;
  assert.throws(()=>validateResults(manifest,actual));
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
    const actual=result(manifest);actual.errors=errors;assert.throws(()=>validateResults(manifest,actual));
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

function initializerSource(site='primary') {
  if(site==='asks'||site==='controls') {
    const source=fs.readFileSync(path.join(root,`scripts/ui-production-${site}-runtime.cjs`),'utf8');
    return extracted(source,'await context.addInitScript(',site==='asks'?'\n  const page =':'\n  const page=').trim().replace(/\);$/,'');
  }
  const source=fs.readFileSync(path.join(root,'scripts/ui-production-runtime-smoke.cjs'),'utf8');
  assert(['primary','configuration'].includes(site));
  const boundaries=site==='primary'
    ? ['await context.addInitScript(','\n  let agent;']
    : ['await configurationContext.addInitScript(','\n      const configurationPage'];
  return extracted(source,...boundaries).trim().replace(/\);$/,'');
}
function storageInitializer(site,protocol,storageDenied=false) {
  const writes=[],globals={location:{protocol},window:{EventSource:class{}}};
  let accesses=0;
  Object.defineProperty(globals,'localStorage',{get(){
    accesses++;
    if(storageDenied)throw new Error('ordinary document storage denied');
    return {setItem:(key,value)=>writes.push([key,value])};
  }});
  vm.runInNewContext('('+initializerSource(site)+')()',globals);
  return {writes,accesses};
}
test('all actual tutorial bootstraps skip opaque storage',()=>{
  for(const site of ['primary','configuration','asks','controls'])for(const protocol of ['data:','about:','blob:','file:']){
    const value=storageInitializer(site,protocol,true);
    assert.equal(value.accesses,0);assert.deepEqual(value.writes,[]);
  }
});
test('all actual tutorial bootstraps preserve HTTP writes and ordinary storage failures',()=>{
  for(const site of ['primary','configuration','asks','controls']){
    for(const protocol of ['http:','https:']){
      const value=storageInitializer(site,protocol);
      assert.equal(value.accesses,1);assert.equal(value.writes.length,1);
      assert.equal(value.writes[0][0],'saturn_viz_tutorial_v2');
      assert.deepEqual(JSON.parse(value.writes[0][1]),{completed:true});
    }
    assert.throws(()=>storageInitializer(site,'http:',true),/ordinary document storage denied/);
  }
});
test('independent errors survive opaque bootstraps and fail the actual global callback',async()=>{
  for(const site of ['primary','configuration','asks','controls']){
    storageInitializer(site,'data:',true);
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
    const actual=result(manifest);actual.errors=errors;
    assert.throws(()=>validateResults(manifest,actual));
  }
});
