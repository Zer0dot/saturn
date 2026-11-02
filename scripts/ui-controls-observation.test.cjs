const {test} = require('node:test');
const assert = require('node:assert/strict');
const {installLabelSampler, validateLabelSamples, validateDeclinePosts} = require('./ui-controls-observation.cjs');
const labels=['Inspect active request controls…','Check restored request state…'];
const fallbacks=['Called search_agents…','Completed search_agents…'];
const row=(text,y=0,opacity=1)=>({text,y,opacity});
function movingFrames() {
  const frames=[{at:0,labels:[row(labels[0])],expanded:[],minimized:['callback']}];
  for(let index=1;index<labels.length;index++)for(let tick=0;tick<5;tick++)frames.push({
    at:frames.length*16,expanded:[],minimized:['callback'],labels:[
      row(labels[index-1],-tick*2,1-tick/5),row(labels[index],10-tick*2,tick/5)]});
  frames.push({at:frames.length*16,labels:[row(fallbacks[1])],expanded:[],minimized:['callback']});
  return frames;
}
test('sampled old and new transforms must both move upward and fade in opposite directions',()=>{
  validateLabelSamples(movingFrames(),{labels,fallbacks,minimizedId:'callback'});
  for(const fault of ['no-motion','no-fade','downward-old','downward-new','wrong-opacity','expanded','wrong-callback','no-overlap','missing-fallback','no-ellipsis','raw-arguments','invalid-style']){
    const frames=movingFrames();
    for(const frame of frames){
      if(fault==='no-motion')frame.labels.forEach(value=>value.y=0);
      if(fault==='no-fade')frame.labels.forEach(value=>value.opacity=1);
      if(fault==='downward-old'&&frame.labels.length===2)frame.labels[0].y*=-1;
      if(fault==='downward-new'&&frame.labels.length===2)frame.labels[1].y*=-1;
      if(fault==='wrong-opacity'&&frame.labels.length===2)frame.labels[1].opacity=1-frame.labels[1].opacity;
      if(fault==='expanded')frame.expanded=['callback'];
      if(fault==='wrong-callback')frame.minimized=['other'];
      if(fault==='no-overlap')frame.labels=frame.labels.slice(-1);
      if(fault==='missing-fallback')frame.labels=frame.labels.filter(value=>!fallbacks.includes(value.text));
      if(fault==='no-ellipsis')frame.labels[0].text='Plain label';
      if(fault==='raw-arguments')frame.labels.push(row('sleep 3…'));
      if(fault==='invalid-style')frame.labels[0].y=NaN;
    }
    assert.throws(()=>validateLabelSamples(frames,{labels,fallbacks,minimizedId:'callback'}),undefined,fault);
  }
});
test('reduced motion requires observed static latest labels, not an animation declaration',()=>{
  const frames=[...labels,fallbacks[1]].flatMap((text,index)=>[0,1].map(tick=>({at:index*32+tick*16,labels:[row(text)]})));
  validateLabelSamples(frames,{labels,fallbacks,reduced:true});
  for(const mutate of [frame=>frame.labels[0].y=1,frame=>frame.labels[0].opacity=0.8,
    frame=>frame.labels.push(row(labels[0]))]){
    const changed=structuredClone(frames);mutate(changed[0]);
    assert.throws(()=>validateLabelSamples(changed,{labels,fallbacks,reduced:true}));
  }
  assert.throws(()=>validateLabelSamples([],{labels,fallbacks,reduced:true}));
});
test('refusal must use exactly one real selected-callback legacy payload',()=>{
  const selected={path:'/api/v1/agents/agent/priority',body:{callback_id:'callback',payload:'User declined to answer.'}};
  validateDeclinePosts([selected],{agentId:'agent',callbackId:'callback'});
  for(const posts of [[],[selected,selected],
    [{...selected,body:{...selected.body,payload:'[]'}}],
    [{...selected,body:{...selected.body,callback_id:'other'}}],
    [{...selected,path:'/api/v1/agents/other/priority'}]])
    assert.throws(()=>validateDeclinePosts(posts,{agentId:'agent',callbackId:'callback'}));
});

test('actual sampler reads only the latest inline group and visible computed values then stops',()=>{
  const queue=[],old={textContent:'old…',style:{display:'inline',visibility:'visible',transform:'matrix(1,0,0,1,0,-2)',opacity:'0.4'}},
    latest={textContent:'new…',style:{display:'inline',visibility:'visible',transform:'matrix(1,0,0,1,0,3)',opacity:'0.6'}},
    hidden={textContent:'hidden…',style:{display:'none',visibility:'visible'}};
  const groups=[{querySelectorAll(){throw Error('historical group must not be sampled');}},
    {querySelectorAll(selector){assert.equal(selector,'labels');return [old,latest,hidden];}}];
  const scope={window:{},selectors:{groupSelector:'groups',labelSelector:'labels',expandedSelector:'expanded',minimizedSelector:'minimized'},
    document:{querySelectorAll(selector){return selector==='groups'?groups:selector==='expanded'?[]:[{dataset:{requestId:'callback'}}];}},
    requestAnimationFrame:callback=>queue.push(callback),getComputedStyle:node=>node.style,
    DOMMatrixReadOnly:class{constructor(value){this.m42=Number(value.slice(7,-1).split(',')[5]);}}};
  require('node:vm').runInNewContext('('+installLabelSampler.toString()+')(selectors)',scope);
  queue.shift()(16);
  const frame=JSON.parse(JSON.stringify(scope.window.__controlsLabelSamples.frames[0]));
  assert.deepEqual(frame,{at:16,labels:[{text:'old…',y:-2,opacity:0.4},{text:'new…',y:3,opacity:0.6}],expanded:[],minimized:['callback']});
  scope.window.__controlsLabelSamples.stopped=true;queue.shift()(32);
  assert.equal(scope.window.__controlsLabelSamples.frames.length,1);assert.equal(queue.length,0);
});
