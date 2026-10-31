const assert = require('node:assert/strict');
const {test} = require('node:test');
const {restoreProvidersRuntime} = require('./ui-production-providers-runtime.cjs');

const origin = 'http://127.0.0.1:8080';
const before = {
  tier: {cheap: 'fixture-model', normal: 'fixture-model', powerful: 'fixture-model'},
  default: {tier: 'normal'}, effort: {value: 'medium'},
  search: {selected: null, providers: {tavily: {set: false, removable: false}, exa: {set: false, removable: false}}},
};
const response = (status, body) => ({status: () => status, json: async () => structuredClone(body)});
function fixture() {
  const calls = [];
  const state = {
    '/settings/tier-models': {...before.tier, cheap: 'owned-provider-model'},
    '/settings/models/default': {tier: 'cheap'}, '/settings/reasoning-effort': {value: 'off'},
    '/custom-providers': {providers: [{id: 'owned', display_name: 'Owned fixture'}, {id: 'foreign', display_name: 'Untouched'}]},
    '/provider-keys': {groq: true},
    '/web-search': {selected: 'exa', providers: {tavily: {set: true, removable: true}, exa: {set: true, removable: true}}},
  };
  const request = {fetch: async (url, options) => {
    assert.equal(new URL(url).origin, origin);
    assert.equal(options.headers.Origin, origin);
    const path = new URL(url).pathname.replace('/api/v1', '');
    calls.push({path, ...options});
    if (options.method === 'GET') {
      assert(Object.hasOwn(state, path), `unexpected GET ${path}`);
      return response(200, state[path]);
    }
    if (options.method === 'POST') {
      assert(Object.hasOwn(state, path), `unexpected POST ${path}`);
      state[path] = structuredClone(options.data);
    } else {
      assert.equal(options.method, 'DELETE');
      if (path === '/custom-providers/owned') state['/custom-providers'].providers.shift();
      else if (path === '/provider-keys/groq') state['/provider-keys'].groq = false;
      else {
        assert.match(path, /^\/web-search\/keys\/(tavily|exa)$/);
        state['/web-search'].providers[path.split('/').at(-1)] = {set: false, removable: false};
        if (Object.values(state['/web-search'].providers).every(value => !value.set)) state['/web-search'].selected = null;
      }
    }
    return response(204);
  }};
  return {calls, state, request};
}
const run = (f, extra = {}) => restoreProvidersRuntime({request: f.request, baseURL: origin + '/?ui-production=1',
  before, providerID: 'owned', displayName: 'Owned fixture', ...extra});
const ownsNothing = f => {
  assert.deepEqual(f.state['/custom-providers'].providers, [{id: 'foreign', display_name: 'Untouched'}]);
  assert.equal(f.state['/provider-keys'].groq, false);
  assert.deepEqual(f.state['/web-search'], before.search);
};

test('exact-Origin cleanup restores canonical settings and removes only owned provider and keys', async () => {
  const f = fixture(); await run(f); ownsNothing(f);
  assert.deepEqual(f.state['/settings/tier-models'], before.tier);
  assert.deepEqual(f.state['/settings/models/default'], before.default);
  assert.deepEqual(f.state['/settings/reasoning-effort'], before.effort);
  assert.equal(f.calls.filter(call => call.method === 'POST').length, 3);
  assert.equal(f.calls.filter(call => call.method === 'DELETE').length, 4);
});

test('cleanup finds its persisted provider when the creation response was not observed', async () => {
  const f = fixture(); await run(f, {providerID: undefined}); ownsNothing(f);
});

test('canonical absence avoids redundant key deletion rather than whitelisting 404', async () => {
  const f = fixture(); f.state['/provider-keys'].groq = false;
  f.state['/web-search'] = structuredClone(before.search);
  await run(f); ownsNothing(f);
  assert.deepEqual(f.calls.filter(call => call.method === 'DELETE').map(call => call.path), ['/custom-providers/owned']);
});

test('a rejected restoration fails while every remaining cleanup is attempted', async () => {
  const f = fixture(), fetch = f.request.fetch;
  f.request.fetch = async (url, options) => new URL(url).pathname.endsWith('/tier-models') && options.method === 'POST'
    ? response(403, {code: 'management_origin_required'}) : fetch(url, options);
  await assert.rejects(run(f), error => error instanceof AggregateError && error.errors.some(item => item.actual === 403));
  ownsNothing(f);
  assert.deepEqual(f.state['/settings/models/default'], before.default);
  assert.deepEqual(f.state['/settings/reasoning-effort'], before.effort);
});

test('transport failure does not prevent unrelated state and key cleanup', async () => {
  const f = fixture(), fetch = f.request.fetch;
  f.request.fetch = async (url, options) => {
    if (options.method === 'POST' && new URL(url).pathname.endsWith('/reasoning-effort')) throw new Error('connection lost');
    return fetch(url, options);
  };
  await assert.rejects(run(f), error => error.errors.some(item => item.message === 'connection lost'));
  ownsNothing(f);
});

test('a successful write response cannot substitute for canonical restored state', async () => {
  const f = fixture(), fetch = f.request.fetch;
  f.request.fetch = async (url, options) => options.method === 'POST' && new URL(url).pathname.endsWith('/models/default')
    ? response(204) : fetch(url, options);
  await assert.rejects(run(f), error => error.errors.some(item => item.message.includes('canonical restore /settings/models/default')));
  ownsNothing(f);
});

test('a no-op provider delete is rejected and does not prevent key cleanup', async () => {
  const f = fixture(), fetch = f.request.fetch;
  f.request.fetch = async (url, options) => options.method === 'DELETE' && new URL(url).pathname.endsWith('/custom-providers/owned')
    ? response(204) : fetch(url, options);
  await assert.rejects(run(f), AggregateError);
  assert.equal(f.state['/custom-providers'].providers.some(row => row.id === 'owned'), true);
  assert.equal(f.state['/provider-keys'].groq, false);
  assert.deepEqual(f.state['/web-search'], before.search);
});

test('failed canonical reads fail closed without suppressing other key cleanup', async () => {
  const f = fixture(), fetch = f.request.fetch;
  f.request.fetch = async (url, options) => options.method === 'GET' && new URL(url).pathname.endsWith('/provider-keys')
    ? response(500, {}) : fetch(url, options);
  await assert.rejects(run(f), error => error.errors.some(item => item.actual === 500));
  assert.deepEqual(f.state['/custom-providers'].providers, [{id: 'foreign', display_name: 'Untouched'}]);
  assert.deepEqual(f.state['/web-search'], before.search);
});
