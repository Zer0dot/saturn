const assert = require('node:assert/strict');
const {test} = require('node:test');
const {cleanupAgents} = require('./ui-cleanup-agents.cjs');

function runtime(steps) {
  const calls=[];
  return {calls,request:{fetch:async(url,options)=>{
    calls.push({url,...options});
    assert.equal(options.headers.Origin,'https://saturn.example');
    const step=steps.shift();assert(step,'unexpected management request');
    assert.equal(options.method,step.method);
    return {status:()=>step.status,text:async()=>JSON.stringify(step.body)};
  }}};
}
const row=(status,id='agent')=>({method:'GET',status:200,body:{id,status}});
const terminate=(status,body)=>({method:'POST',status,body});
async function run(fixture,extra={}){
  return cleanupAgents({request:fixture.request,baseURL:'https://saturn.example/?ui-production=1',ids:['agent'],delay:async()=>{},...extra});
}

test('canonical already-terminal fixture sends no unsafe redundant terminate',async()=>{
  const fixture=runtime([row('terminated')]);
  const result=await run(fixture);
  assert.deepEqual(result.failures,[]);assert.equal(fixture.calls.length,1);
  assert.equal(result.receipts[0].terminate.length,0);
});

test('202 requires canonical terminal state and subsequent workspace-clean reconciliation',async()=>{
  for(const final of [terminate(200,{terminated:true,workspace_cleaned:true}),terminate(409,{code:'already_terminated',error:'Agent is already terminated'})]){
    const fixture=runtime([row('idle'),terminate(202,{terminated:true,workspace_cleaned:false}),row('terminated'),final,row('terminated')]);
    const result=await run(fixture);
    assert.deepEqual(result.failures,[]);
    assert.deepEqual(result.receipts[0].terminate.map(response=>response.status),[202,final.status]);
    assert.equal(fixture.calls.filter(call=>call.method==='POST').length,2);
  }
});

test('unexpected status records its bounded body, fails cleanup, and still attempts other fixtures',async()=>{
  const fixture=runtime([row('idle'),terminate(403,{code:'management_origin_required',error:'denied'}),row('idle'),row('terminated','other')]);
  const result=await run(fixture,{ids:['agent','other']});
  assert.equal(result.failures.length,1);
  assert.equal(result.receipts[0].terminate[0].status,403);
  assert.equal(result.receipts[0].terminate[0].body.code,'management_origin_required');
  assert(result.receipts[1].outcome);
});

test('202 with malformed body or nonterminal canonical state never passes',async()=>{
  for(const [body,status] of [[{terminated:false,workspace_cleaned:false},'terminated'],[{terminated:true,workspace_cleaned:false},'idle']]){
    const fixture=runtime([row('idle'),terminate(202,body),row(status)]);
    const result=await run(fixture);
    assert.equal(result.failures.length,1);assert(!result.receipts[0].outcome);
  }
});

test('perpetually pending workspace cleanup fails after the retry bound',async()=>{
  const fixture=runtime([row('idle'),terminate(202,{terminated:true,workspace_cleaned:false}),row('terminated')]);
  const result=await run(fixture,{attempts:1});
  assert.equal(result.failures.length,1);
  assert.match(result.failures[0].error,/workspace cleanup remained pending/);
});

test('canonical read failures are bounded, explicit, and never followed by a write',async()=>{
  const fixture=runtime([{method:'GET',status:403,body:{code:'management_origin_required',error:'x'.repeat(2000)}}]);
  const result=await run(fixture);
  assert.equal(result.failures.length,1);assert.equal(fixture.calls.length,1);
  assert.equal(result.receipts[0].canonical[0].http_status,403);
  assert.equal(result.receipts[0].canonical[0].body.error.length,512);
  assert.equal(result.receipts[0].terminate.length,0);
});
