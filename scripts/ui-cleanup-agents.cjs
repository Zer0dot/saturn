const assert = require('node:assert/strict');

// Cleanup is a real management operation, not a broad HTTP-status whitelist.
module.exports.cleanupAgents = async ({request, baseURL, ids, attempts=20, delay=()=>new Promise(resolve=>setTimeout(resolve,100))}) => {
  const base = new URL(baseURL), receipts = [], failures = [];
  const bounded = body => Object.fromEntries(
    ['terminated','workspace_cleaned','code','error'].filter(key=>body?.[key]!==undefined)
      .map(key=>[key,typeof body[key]==='string'?body[key].slice(0,512):body[key]]));
  const call = async (method, id) => {
    const response = await request.fetch(new URL(`/api/v1/agents/${encodeURIComponent(id)}${method==='POST'?'/terminate':''}`,base).href,
      {method,headers:{Origin:base.origin}});
    const raw = await response.text();
    let body;try{body=JSON.parse(raw);}catch{body={error:raw.slice(0,512)};}
    return {status:response.status(),body};
  };
  for(const id of new Set(ids)){
    const receipt={id,canonical:[],terminate:[]};receipts.push(receipt);
    try{
      assert(typeof id==='string' && id.length>0,'cleanup target must be a real agent ID');
      const canonical = async () => {
        const response=await call('GET',id);
        const row={http_status:response.status,id:response.body?.id,status:response.body?.status,body:bounded(response.body)};
        receipt.canonical.push(row);
        assert.equal(response.status,200,`GET target failed: ${JSON.stringify(row)}`);
        assert.equal(row.id,id,'canonical target ID changed');
        assert.equal(typeof row.status,'string','canonical target status missing');
        return row;
      };
      if((await canonical()).status==='terminated'){
        receipt.outcome='already terminal; no additional terminate request';
        continue;
      }
      for(let attempt=0;attempt<attempts;attempt++){
        const response=await call('POST',id), body=response.body;
        receipt.terminate.push({status:response.status,body:bounded(body)});
        const row=await canonical();
        assert.equal(row.status,'terminated',`terminate did not reach canonical terminal state: ${JSON.stringify(receipt.terminate.at(-1))}`);
        if(response.status===200 && body?.terminated===true && body?.workspace_cleaned===true){
          receipt.outcome='terminal and workspace cleaned';break;
        }
        if(response.status===409 && body?.code==='already_terminated'){
          receipt.outcome='terminal and cleanup reconciled by already_terminated';break;
        }
        assert(response.status===202 && body?.terminated===true && body?.workspace_cleaned===false,
          `unexpected terminate response: ${JSON.stringify(receipt.terminate.at(-1))}`);
        if(attempt+1<attempts)await delay();
      }
      assert(receipt.outcome,'workspace cleanup remained pending after bounded retries');
    }catch(error){receipt.error=error.message;failures.push({id,error:error.message});}
  }
  return {receipts,failures};
};
