const assert = require('node:assert/strict');
const {test} = require('node:test');
const {historyAskTimeline} = require('./ui-production-dogfood-runtime.cjs');

const callback = {id:'cb',created_at:1,resolved_at:3};
const row = (seq,created_at,message_id='message-'+seq) => ({seq,created_at,message_id});

test('adjacent question and answer retain one activity group before later history',()=>{
  const timeline=historyAskTimeline([row(1,4),row(2,5)],callback);
  assert.deepEqual(timeline.ids,['ask-cb','message-1','message-2']);
  assert.deepEqual(timeline.groups.map(group=>group.events),[['ask-cb','ask-cb-answer']]);
});

test('canonical history between question and answer keeps both activity identities',()=>{
  const timeline=historyAskTimeline([row(187,2),row(188,4)],callback);
  assert.deepEqual(timeline.ids,['ask-cb','message-187','ask-cb-answer','message-188']);
  assert.deepEqual(timeline.groups.map(group=>group.events),[['ask-cb'],['ask-cb-answer']]);
});

test('equal timestamps preserve canonical seq order before Ask events',()=>{
  const timeline=historyAskTimeline([row(187,3),row(188,3,null),row(189,4)],callback);
  assert.deepEqual(timeline.ids,['ask-cb','message-187','history-188','ask-cb-answer','message-189']);
  assert.deepEqual(timeline.groups.map(group=>group.events),[['ask-cb'],['ask-cb-answer']]);
});
