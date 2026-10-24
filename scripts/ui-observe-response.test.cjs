const assert = require('node:assert/strict');
const {EventEmitter} = require('node:events');
const {test} = require('node:test');
const {withResponses,withEvent} = require('./ui-observe-response.cjs');

test('action failure detaches an admitted response wait and preserves the case failure', async () => {
  const page = new EventEmitter();
  const failure = new Error('SAVE intercepted by a dialog');
  await assert.rejects(withResponses(page, [() => true], async () => { throw failure; }, 5), error => error === failure);
  assert.equal(page.listenerCount('response'), 0);
  await new Promise(resolve => setTimeout(resolve, 15));
});

test('a wait timeout during a failing action is observed rather than process-fatal', async () => {
  const page = new EventEmitter();
  const failure = new Error('action failed later');
  await assert.rejects(withResponses(page, [() => true], async () => {
    await new Promise(resolve => setTimeout(resolve, 15)); throw failure;
  }, 5), error => error === failure);
  assert.equal(page.listenerCount('response'), 0);
});

test('all real responses may arrive during the action without losing their identities', async () => {
  const page = new EventEmitter();
  const create = {kind:'create', id:'real-id'}, send = {kind:'priority', id:'real-message'};
  const result = await withResponses(page, [r => r.kind === 'create', r => r.kind === 'priority'], async () => {
    page.emit('response', {kind:'unrelated'}); page.emit('response', create); page.emit('response', send);
  });
  assert.deepEqual(result, [create, send]);
  assert.equal(page.listenerCount('response'), 0);
});

test('missing responses fail the case and release the listener', async () => {
  const page = new EventEmitter();
  await assert.rejects(withResponses(page, [() => false], async () => {}, 5), /Timed out waiting/);
  assert.equal(page.listenerCount('response'), 0);
});


test('download events share the observed action lifetime and clean up on early failure', async () => {
  const page = new EventEmitter();
  const expected={suggestedFilename:()=> 'real-download.tar.gz'};
  assert.equal(await withEvent(page,'download',()=>true,async()=>page.emit('download',expected)),expected);
  assert.equal(page.listenerCount('download'),0);
  const failure=new Error('Export link intercepted');
  await assert.rejects(withEvent(page,'download',()=>true,async()=>{throw failure;},5),error=>error===failure);
  assert.equal(page.listenerCount('download'),0);
  await new Promise(resolve=>setTimeout(resolve,15));
});
