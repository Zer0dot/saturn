const assert = require('node:assert/strict');
const {test} = require('node:test');
const {holdRealResponse} = require('./ui-held-response.cjs');

function interception({reject = false} = {}) {
  const events = [];
  let handler;
  const page = {
    route: async (_, value) => { handler = value; },
    unroute: async () => { events.push('unroute'); },
  };
  const route = method => ({
    request: () => ({method: () => method}),
    continue: async () => { events.push('continue'); },
    fetch: async () => { events.push('fetch'); return {status: 200}; },
    fulfill: async ({response}) => {
      assert.equal(response.status, 200);
      events.push('fulfill');
      if (reject) throw new Error('delayed fulfillment failed');
    },
  });
  return {page, route, events, dispatch: value => handler(value)};
}

test('held upstream handler settles before unroute and release is idempotent', async () => {
  const fixture = interception();
  const held = await holdRealResponse(fixture.page, '**/endpoint', request => request.method() === 'POST');
  const pending = fixture.dispatch(fixture.route('POST'));
  await Promise.resolve();
  assert(held.captured());
  assert.deepEqual(fixture.events, ['fetch']);
  await Promise.all([held.release(), held.release(), pending]);
  assert.deepEqual(fixture.events, ['fetch', 'fulfill', 'unroute']);
});

test('a route failure is checked by release rather than an unhandled rejection', async () => {
  const fixture = interception({reject: true});
  const held = await holdRealResponse(fixture.page, '**/endpoint', () => true);
  const pending = fixture.dispatch(fixture.route('POST'));
  await Promise.resolve();
  await assert.rejects(held.release(), /delayed fulfillment failed/);
  await pending;
  assert.deepEqual(fixture.events, ['fetch', 'fulfill', 'unroute']);
});

test('only the first matching request is held; other live responses continue', async () => {
  const fixture = interception();
  const held = await holdRealResponse(fixture.page, '**/endpoint', request => request.method() === 'POST');
  await fixture.dispatch(fixture.route('GET'));
  const pending = fixture.dispatch(fixture.route('POST'));
  await fixture.dispatch(fixture.route('POST'));
  await held.release();
  await pending;
  assert.deepEqual(fixture.events, ['continue', 'fetch', 'continue', 'fulfill', 'unroute']);
});
