const assert = require('node:assert/strict');
const {test} = require('node:test');
const {EventEmitter} = require('node:events');
const {runLegacySettings} = require('./ui-legacy-settings-runtime.cjs');

// These adapters test the actual driver/oracles, not production UI or storage.
const harness = (options = {}) => {
  const baseURL = 'http://127.0.0.1:4321/ignored?ui=production';
  const events = [], outcomes = [], calls = [], agents = new Map(), integrations = new Map();
  agents.set('foreign-agent', {id: 'foreign-agent', title: 'Foreign', status: 'idle'});
  let prompt = options.absentPrompt ? null : 'Prior effective instructions';
  let paused = options.priorPaused ?? false, ownedAgent, nextIntegration = 0, pageCount = 0;
  const priorPrompt = prompt ?? '', priorPaused = paused;
  const copy = value => structuredClone(value);
  const backend = async (method, endpoint, data, origin = 'api') => {
    calls.push({method, endpoint, data: copy(data), origin});
    if (endpoint === 'settings/system-prompt') {
      if (method === 'PUT') {
        if (options.restorePromptFails && data.value === priorPrompt) throw new Error('restore prompt failed');
        prompt = data.value;
      } else assert.equal(method, 'GET');
      return {value: prompt};
    }
    if (endpoint === 'dispatcher/status') return {paused};
    if (endpoint === 'dispatcher/pause' || endpoint === 'dispatcher/resume') {
      assert.equal(method, 'POST');
      const value = endpoint.endsWith('/pause');
      if (options.restoreDispatcherFails && value === priorPaused) throw new Error('restore dispatcher failed');
      paused = value;
      return null;
    }
    if (endpoint === 'agents') {
      assert.equal(method, 'POST');
      ownedAgent = {id: 'owned-agent', title: data.title, status: 'idle'};
      agents.set(ownedAgent.id, ownedAgent);
      return copy(ownedAgent);
    }
    const match = /^agents\/([^/]+)\/integrations(?:\/([^/]+))?$/.exec(endpoint);
    assert(match, 'unexpected API call: ' + endpoint);
    assert.equal(match[1], ownedAgent.id, 'only owned agent integrations may be used');
    const id = match[2];
    if (method === 'POST') {
      assert.equal(id, undefined);
      const {name, kind, ...config} = copy(data);
      const row = {id: 'owned-integration-' + ++nextIntegration, agent_id: ownedAgent.id,
        name, kind, config: {...config, credential_status: 'missing'}};
      integrations.set(row.id, row);
      return copy(row);
    }
    if (method === 'DELETE') {
      assert(integrations.has(id), 'delete must target a created integration');
      if (!options.integrationCleanupFails) integrations.delete(id);
      return null;
    }
    if (method === 'GET' && !id) return copy([...integrations.values()]);
    const row = integrations.get(id);
    assert(row, 'canonical integration exists');
    if (method === 'PUT') {
      row.name = data.name;
      Object.assign(row.config, copy(data.config_patch));
      row.edited = true;
      return copy(row);
    }
    assert.equal(method, 'GET');
    const result = copy(row);
    const [phase, field] = (options.badDetail || '').split('.');
    if ((phase === 'create' && id === 'owned-integration-1') || (phase === 'edit' && row.edited))
      result.config[field] = field === 'credential_status' ? 'set' : 'incorrect canonical value';
    return result;
  };
  const response = (request, body, rejected = false) => ({request: () => request, url: request.url,
    ok: () => {
      if (rejected && options.createFailure.okError) throw options.createFailure.okError;
      return !rejected;
    },
    json: async () => { if (rejected) events.push('rejected:create:json'); return copy(body); },
    status: () => {
      events.push('diagnostic:status');
      assert(rejected, 'successful responses must not read diagnostic getters');
      if (options.createFailure.statusThrows) throw new Error('status getter failed');
      return options.createFailure.status;
    },
    text: async () => {
      events.push('diagnostic:body');
      assert(rejected, 'successful responses must not read diagnostic getters');
      if (options.createFailure.bodyThrows) throw new Error('body getter failed');
      return options.createFailure.body;
    }});
  const request = (method, path, body) => ({method: () => method,
    url: () => 'http://127.0.0.1:4321/api/v1/' + path, postDataJSON: () => copy(body)});
  const page = new EventEmitter();
  let settings = false, loaded = false, failed = false, draft = '', selected, form, closed = false;
  let handler, currentCase = 0;
  const pending = new Set();
  const emitResponse = (req, body, rejected = false) => page.emit('response', response(req, body, rejected));
  const send = async (method, path, body) => {
    const req = request(method, path, body);
    page.emit('request', req);
    if (options.createFailure && method === 'POST' && path.endsWith('/integrations')) {
      calls.push({method, endpoint: path, data: copy(body), origin: 'page'});
      emitResponse(req, options.createFailure.body, true);
      return;
    }
    const result = await backend(method, path, body, 'page');
    emitResponse(req, result);
    return result;
  };
  const hydrate = async () => {
    const req = request('GET', 'settings/system-prompt');
    page.emit('request', req);
    const receive = body => {
      loaded = true;
      draft = body.value ?? '';
      events.push('hydrated');
      emitResponse(req, body);
    };
    if (!handler) return receive(await backend('GET', 'settings/system-prompt', undefined, 'page'));
    const route = {
      request: () => req,
      fetch: async () => {
        events.push('held:upstream-fetch');
        return backend('GET', 'settings/system-prompt', undefined, 'route');
      },
      fulfill: async ({response: body}) => {
        events.push('held:fulfill');
        if (options.routeFulfillFails) throw new Error('held route fulfill failed');
        receive(body);
      },
      abort: async reason => {
        assert.equal(reason, 'failed');
        events.push('abort:failed');
        if (options.routeAbortFails) throw new Error('hydration route abort failed');
        failed = true;
      },
      continue: async () => receive(await backend('GET', 'settings/system-prompt', undefined, 'route')),
    };
    const task = Promise.resolve(handler(route));
    pending.add(task);
    task.finally(() => pending.delete(task));
    await Promise.resolve();
  };
  const fields = {post_thing: 'name', 'https://example.com/api': 'url', 'Header-Name': 'headerName',
    value: 'headerValue', 'Description shown to the agent in its tool list': 'tool_description'};
  const locator = (kind, value, index = 0) => {
    const node = {
      locator: selector => {
        if (selector === '..') return locator(kind === 'promptHeading' ? 'promptSection' : 'form');
        if (kind === 'promptSection' && selector === 'textarea') return locator('promptEditor');
        if (kind === 'form' && ['textarea', 'select', 'input[type=password]'].includes(selector))
          return locator(selector);
        throw new Error('unexpected nested locator ' + kind + ': ' + selector);
      },
      filter: () => node,
      nth: n => locator(kind, value, n),
      getByRole: (role, spec) => {
        assert.equal(role, 'button');
        return locator(kind === 'promptSection' ? 'promptSave' : 'formButton', spec.name);
      },
      getByPlaceholder: name => locator('field', fields[name]),
      getByText: text => locator(kind === 'httpSection' ? 'editRow' : 'text', text),
      waitFor: async () => {
        if (kind === 'promptHeading') assert(settings);
        if (kind === 'formHeading' || kind === 'form') assert(form);
        if (kind === 'text') {
          if (value.startsWith('Instructions could not load.')) assert(failed);
          else if (value.startsWith('This form cannot store credentials.')) assert(!options.missingLimitation);
          else { assert.equal(value, 'bearer (fixed)'); assert.equal(form.auth_kind, 'bearer'); }
        }
      },
      count: async () => {
        if (kind === 'production') return 0;
        if (kind === 'promptSection') return Number(settings);
        if (kind === 'form') return Number(Boolean(form));
        if (kind === 'input[type=password]') return options.passwordInput ? 1 : 0;
        if (kind === 'select') return form.id ? 1 : 2;
        throw new Error('unexpected count ' + kind);
      },
      isVisible: async () => { assert.equal(value, 'Add HTTP integration manually'); return Boolean(selected); },
      isDisabled: async () => !loaded && !options.admitUnhydrated,
      inputValue: async () => draft,
      textContent: async () => form.tool_name,
      fill: async text => {
        if (kind === 'promptEditor') { assert(loaded); draft = text; events.push('admitted-input'); }
        else if (kind === 'search') selected = [...agents.values()].find(row => row.title === text);
        else if (kind === 'textarea') form.body_schema = JSON.parse(text);
        else { assert.equal(kind, 'field'); assert(value); form[value] = text; }
      },
      press: async key => { assert.equal(kind, 'search'); assert.equal(key, 'Enter'); assert(selected); },
      selectOption: async text => { assert.equal(kind, 'select'); form[index ? 'auth_kind' : 'method'] = text; },
      evaluate: async () => {
        if (kind === 'promptEditor') events.push('forged-input');
        else {
          assert.equal(kind, 'promptSave');
          events.push('forged-click');
          if (options.forgedWriteAt === currentCase)
            await send('PUT', 'settings/system-prompt', {value: 'Forbidden unhydrated replacement'});
        }
      },
      click: async () => {
        if (kind === 'settings') { settings = true; await hydrate(); return; }
        if (kind === 'button' && value === 'LOADOUT') { assert(selected); return; }
        if (kind === 'button' && value === 'Add HTTP integration manually') {
          form = {method: 'GET', auth_kind: 'none', body_schema: {}};
          return;
        }
        if (kind === 'editRow') {
          const row = [...integrations.values()].find(row => row.name === value);
          assert(row);
          const [headerName, headerValue] = Object.entries(row.config.headers)[0];
          form = {...copy(row.config), id: row.id, name: row.name, headerName, headerValue};
          return;
        }
        if (kind === 'promptSave') {
          assert(loaded);
          await send('PUT', 'settings/system-prompt', {value: draft});
          settings = false;
          return;
        }
        assert.equal(kind, 'formButton');
        if (value === '+ Add') return;
        assert.equal(value, form.id ? 'Save' : 'Create');
        const config = {kind: 'http', url: form.url, method: form.method,
          headers: {[form.headerName]: form.headerValue}, body_schema: form.body_schema,
          tool_description: form.tool_description};
        const body = form.id ? {name: form.name, config_patch: config} :
          {...config, name: form.name, auth_kind: form.auth_kind, tool_name: form.name};
        const phase = form.id ? 'edit' : 'create';
        options.outbound?.(phase, body);
        await send(form.id ? 'PUT' : 'POST', `agents/${selected.id}/integrations` + (form.id ? '/' + form.id : ''), body);
        form = undefined;
      },
    };
    return node;
  };
  Object.assign(page, {
    getByRole: (role, spec) => {
      if (role === 'heading') return locator(spec.name === 'System Prompt Addendum' ? 'promptHeading' : 'formHeading');
      assert.equal(role, 'button');
      return locator('button', spec.name);
    },
    getByTitle: title => { assert.equal(title, 'Settings'); return locator('settings'); },
    getByPlaceholder: name => { assert.equal(name, 'Search agents...'); return locator('search'); },
    locator: selector => {
      if (selector === '[data-production-ui]') return locator('production');
      assert.equal(selector, 'div.mb-4');
      return locator('httpSection');
    },
    getByText: text => locator('text', text),
    keyboard: {press: async key => { assert.equal(key, 'Control+e'); }},
    goto: async href => {
      assert.equal(href, 'http://127.0.0.1:4321/');
      events.push('navigate:owned-legacy-root');
      settings = loaded = failed = false;
      draft = ''; form = undefined;
    },
    evaluate: async () => { events.push('frame'); await Promise.resolve(); },
    route: async (pattern, fn) => {
      assert.equal(pattern, '**/api/v1/settings/system-prompt');
      assert.equal(handler, undefined, 'previous route must be removed');
      events.push('route:install');
      handler = fn;
    },
    unroute: async (pattern, fn) => {
      assert.equal(pattern, '**/api/v1/settings/system-prompt');
      assert.equal(fn, handler);
      assert.equal(pending.size, 0, 'route handlers must be drained before unroute');
      events.push('route:remove');
      handler = undefined;
      if (options.unrouteFails) throw new Error('route removal failed');
    },
    close: async () => {
      events.push('close:owned-page');
      assert.equal(pending.size, 0, 'close cannot abandon active route handlers');
      if (options.closeFails) throw new Error('owned page close failed');
      closed = true;
    },
    isClosed: () => closed,
  });
  const context = {
    newPage: async () => { pageCount++; if (options.pageSetupFails) throw new Error('owned page setup failed'); return page; },
    request: {fetch: async (href, init) => {
      const url = new URL(href);
      assert.equal(url.origin, 'http://127.0.0.1:4321');
      assert.equal(init.headers.Origin, url.origin);
      const match = /^\/api\/v1\/agents\/([^/]+)(\/terminate)?$/.exec(url.pathname);
      assert(match);
      assert.equal(match[1], ownedAgent.id, 'canonical cleanup cannot target foreign agents');
      const row = agents.get(match[1]);
      if (init.method === 'POST') {
        assert.equal(match[2], '/terminate');
        events.push('cleanup:owned-agent');
        if (!options.agentCleanupFails) row.status = 'terminated';
      } else { assert.equal(init.method, 'GET'); assert.equal(match[2], undefined); }
      const body = init.method === 'GET' ? row : {terminated: true, workspace_cleaned: true};
      return {status: () => options.agentCleanupFails && init.method === 'POST' ? 500 : 200,
        text: async () => JSON.stringify(body)};
    }},
  };
  const check = async (name, action) => {
    const index = ++currentCase;
    events.push('child:' + index);
    if (options.skipChild === index) { outcomes.push({name, skipped: true}); return; }
    try { await action(); outcomes.push({name, passed: true}); }
    catch (error) { outcomes.push({name, passed: false, error}); }
  };
  const until = async (read, predicate, label) => {
    for (let i = 0; i < 20; i++) {
      const value = await read();
      if (predicate(value)) return value;
      await Promise.resolve();
    }
    throw new Error('adapter wait failed: ' + label);
  };
  return {
    run: () => runLegacySettings({context, api: backend, check, until, baseURL}),
    events, outcomes, calls, integrations, agents,
    state: () => ({prompt, paused, pageCount, closed, handler, pending: pending.size}),
    priorPrompt, priorPaused,
  };
};

const assertCleanup = h => {
  const state = h.state();
  assert.equal(state.prompt, h.priorPrompt);
  assert.equal(state.paused, h.priorPaused);
  assert.equal(state.pageCount, 1);
  assert.equal(state.closed, true);
  assert.equal(state.pending, 0);
  assert.equal(state.handler, undefined);
  assert.equal(h.integrations.size, 0);
  assert.equal(h.agents.get('foreign-agent').status, 'idle');
  assert.equal(h.agents.get('owned-agent').status, 'terminated');
};

test('import is side-effect free and exports only the section', () => {
  const crypto = require('node:crypto');
  const http = require('node:http');
  const https = require('node:https');
  const net = require('node:net');
  const filename = require.resolve('./ui-legacy-settings-runtime.cjs');
  const cached = require.cache[filename];
  const originals = [crypto.randomUUID, http.request, https.request, net.connect, global.setTimeout];
  const forbidden = () => { throw new Error('import started runtime work'); };
  try {
    crypto.randomUUID = http.request = https.request = net.connect = global.setTimeout = forbidden;
    delete require.cache[filename];
    const actual = require('./ui-legacy-settings-runtime.cjs');
    assert.deepEqual(Object.keys(actual), ['runLegacySettings']);
    assert.equal(typeof actual.runLegacySettings, 'function');
  } finally {
    [crypto.randomUUID, http.request, https.request, net.connect, global.setTimeout] = originals;
    require.cache[filename] = cached;
  }
});

test('five unique actual callbacks complete, routes drain and only owned fixtures are cleaned', async () => {
  const h = harness();
  await h.run();
  assert.equal(h.outcomes.length, 5);
  assert.equal(new Set(h.outcomes.map(row => row.name)).size, 5);
  assert(h.outcomes.every(row => row.passed));
  assertCleanup(h);
  const sequence = ['held:upstream-fetch', 'forged-input', 'forged-click', 'held:fulfill', 'route:remove', 'admitted-input'];
  let position = -1;
  for (const item of sequence) { position = h.events.indexOf(item, position + 1); assert(position >= 0, item); }
  assert.equal(h.events.filter(item => item === 'abort:failed').length, 1);
  assert.equal(h.events.filter(item => item === 'route:install').length, 2);
  assert.equal(h.events.filter(item => item === 'route:remove').length, 2);
  const browserWrites = h.calls.filter(call => call.origin === 'page' && call.method === 'PUT' && call.endpoint === 'settings/system-prompt');
  assert.deepEqual(browserWrites.map(call => call.data), [{value: browserWrites[0].data.value}, {value: ''}]);
  assert.match(browserWrites[0].data.value, /^Legacy admitted edit /);
  const reads = h.calls.filter(call => call.origin === 'api' && call.method === 'GET' && /integrations\//.test(call.endpoint));
  assert.equal(reads.length, 3, 'separate create detail, pre-edit detail, and post-edit detail GETs');
});

test('all three actual outbound HTTP fixture URLs use the admitted example.com host and original paths', async () => {
  const h = harness();
  await h.run();
  const writes = h.calls.filter(call => ['POST', 'PUT'].includes(call.method) && /\/integrations/.test(call.endpoint));
  assert.deepEqual(writes.map(call => call.data.config_patch?.url ?? call.data.url), [
    'https://example.com/legacy-tokenless', 'https://example.com/legacy-original', 'https://example.com/legacy-edited',
  ]);
  assert.equal(h.events.some(event => event.startsWith('diagnostic:')), false);
  assertCleanup(h);
});

for (const [name, createFailure] of [
  ['original status and escaped body', {status: 422, body: 'ORIGINAL\nrejection'}],
  ['bounded escaped body prefix', {status: 400, body: '\0'.repeat(1000) + 'UNRETAINED_TAIL'}],
  ['status getter failure', {status: 400, body: 'ORIGINAL rejection', statusThrows: true}],
  ['body getter failure', {status: 400, body: 'UNREAD body', bodyThrows: true}],
  ['both diagnostic getter failures', {status: 400, body: 'UNREAD body', statusThrows: true, bodyThrows: true}],
]) test('non-OK create preserves its assertion and cleanup with ' + name, async () => {
  const h = harness({createFailure});
  await assert.rejects(h.run(), AggregateError);
  assert.equal(h.outcomes.length, 5);
  const error = h.outcomes[3].error;
  assert(error instanceof assert.AssertionError);
  assert.equal(error.actual, false);
  assert.equal(error.expected, true);
  assert.match(error.message, /^tokenless create failed/);
  assert(error.message.includes('status=' + (createFailure.statusThrows ? 'UNAVAILABLE' : createFailure.status)));
  const encoded = JSON.stringify(createFailure.body);
  assert(error.message.includes('body=' + (createFailure.bodyThrows ? 'UNAVAILABLE' :
    encoded.slice(0, 2048) + (encoded.length > 2048 ? ' [truncated]' : ''))));
  assert(error.message.length < 2300, 'diagnostic message remains bounded after escaping');
  assert.equal(error.message.includes('UNRETAINED_TAIL'), false);
  assert.deepEqual(h.events.filter(event => event.startsWith('diagnostic:')), ['diagnostic:status', 'diagnostic:body']);
  assert.equal(h.events.includes('rejected:create:json'), false);
  const editSeed = h.calls.findIndex(call => call.method === 'POST' && call.origin === 'api' && /\/integrations$/.test(call.endpoint));
  assert(editSeed >= 0);
  assert.equal(h.calls.slice(0, editSeed).some(call => call.method === 'GET' && /\/integrations\//.test(call.endpoint)), false,
    'non-OK create must abort before its persisted-detail GET');
  assert.equal(h.outcomes[4].passed, true, 'eligible edit child still executes');
  assertCleanup(h);
});

test('an original response predicate error is not replaced or diagnosed as a non-OK response', async () => {
  const original = new Error('original response getter failed');
  const h = harness({createFailure: {status: 400, body: 'UNREAD body', okError: original}});
  await assert.rejects(h.run(), AggregateError);
  assert.equal(h.outcomes[3].error, original);
  assert.equal(h.events.some(event => event.startsWith('diagnostic:')), false);
  assert.equal(h.events.includes('rejected:create:json'), false);
  assert.equal(h.outcomes[4].passed, true);
  assertCleanup(h);
});

test('effective absent instructions restore as empty and prior paused dispatcher remains paused', async () => {
  const h = harness({absentPrompt: true, priorPaused: true});
  await h.run();
  assertCleanup(h);
  assert.deepEqual(h.calls.filter(call => call.endpoint === 'settings/system-prompt' && call.method === 'PUT').at(-1).data, {value: ''});
});

for (const [name, outbound] of [
  ['wrong create field', (phase, body) => { if (phase === 'create') body.method = 'DELETE'; }],
  ['extra create credential', (phase, body) => { if (phase === 'create') body.credential_token = ''; }],
  ['wrong edit kind', (phase, body) => { if (phase === 'edit') body.config_patch.kind = 'mcp'; }],
  ['extra edit immutable field', (phase, body) => { if (phase === 'edit') body.config_patch.auth_kind = 'bearer'; }],
  ['extra outer edit field', (phase, body) => { if (phase === 'edit') body.tool_name = 'unexpected'; }],
]) test('actual outbound deepEqual rejects ' + name, async () => {
  const h = harness({outbound});
  await assert.rejects(h.run(), AggregateError);
  assert.equal(h.outcomes.filter(row => row.passed === false).length, 1);
  assert.equal(h.outcomes.length, 5, 'shared check continues after failed child');
  assertCleanup(h);
});

for (const badDetail of ['create.url', 'create.auth_kind', 'create.credential_status',
  'edit.url', 'edit.tool_name', 'edit.auth_kind', 'edit.credential_status'])
  test('independent authenticated detail oracle rejects ' + badDetail, async () => {
    const h = harness({badDetail});
    await assert.rejects(h.run(), AggregateError);
    assert.equal(h.outcomes.filter(row => row.passed === false).length, 1);
    assertCleanup(h);
  });

for (const [name, options] of [['password entry', {passwordInput: true}], ['missing credential limitation', {missingLimitation: true}]])
  test('owned create and edit form oracle rejects ' + name, async () => {
    const h = harness(options);
    await assert.rejects(h.run(), AggregateError);
    assert.equal(h.outcomes[3].passed, false);
    assert.equal(h.outcomes[4].passed, false);
    assertCleanup(h);
  });

test('a swallowed child failure still rejects after eligible later callbacks and cleanup', async () => {
  const h = harness({admitUnhydrated: true});
  await assert.rejects(h.run(), /child callbacks succeeded/);
  assert.equal(h.outcomes[0].passed, false);
  assert.equal(h.outcomes[4].passed, true);
  assert.equal(h.outcomes.length, 5);
  assertCleanup(h);
});

for (const forgedWriteAt of [1, 2])
  test('actual request observer rejects forged unhydrated PUT in child ' + forgedWriteAt, async () => {
    const h = harness({forgedWriteAt});
    await assert.rejects(h.run(), /emitted a placeholder PUT/);
    assert.equal(h.outcomes[forgedWriteAt - 1].passed, false);
    assert.equal(h.outcomes[4].passed, true);
    assertCleanup(h);
  });

test('an unreached callback cannot be padded into completion', async () => {
  const h = harness({skipChild: 1});
  await assert.rejects(h.run(), /child callback was not executed/);
  assert.equal(h.outcomes.filter(row => row.passed).length, 4);
  assertCleanup(h);
});

for (const [name, options, message] of [
  ['held transport', {routeFulfillFails: true}, 'held route fulfill failed'],
  ['aborted transport', {routeAbortFails: true}, 'hydration route abort failed'],
  ['route removal', {unrouteFails: true}, 'route removal failed'],
  ['integration cleanup verification', {integrationCleanupFails: true}, 'owned integration still exists'],
  ['agent cleanup verification', {agentCleanupFails: true}, 'terminate did not reach canonical terminal state'],
  ['prompt restoration', {restorePromptFails: true}, 'restore prompt failed'],
  ['dispatcher restoration', {restoreDispatcherFails: true}, 'restore dispatcher failed'],
  ['page close', {closeFails: true}, 'owned page close failed'],
]) test(name + ' failure is surfaced without skipping remaining cleanup', async () => {
  const h = harness(options);
  await assert.rejects(h.run(), error => error instanceof AggregateError && error.message.includes(message));
  assert(h.events.includes('cleanup:owned-agent'));
  assert(h.events.includes('close:owned-page'));
  assert.equal(h.state().pending, 0);
  assert.equal(h.state().handler, undefined);
  assert.equal(h.agents.get('foreign-agent').status, 'idle');
  assert.equal(h.outcomes.length, 5);
});

test('multiple cleanup failures are all surfaced after real child completion', async () => {
  const h = harness({restorePromptFails: true, restoreDispatcherFails: true, closeFails: true});
  await assert.rejects(h.run(), error => {
    assert(error instanceof AggregateError);
    for (const message of ['restore prompt failed', 'restore dispatcher failed', 'owned page close failed'])
      assert(error.message.includes(message));
    return true;
  });
  assert.equal(h.outcomes.filter(row => row.passed).length, 5);
  assert.equal(h.integrations.size, 0);
  assert(h.events.includes('cleanup:owned-agent'));
});

test('page setup failure restores dispatcher and never reports unreachable cases as passes', async () => {
  const h = harness({pageSetupFails: true});
  await assert.rejects(h.run(), /owned page setup failed/);
  assert.equal(h.outcomes.length, 0);
  assert.equal(h.state().paused, h.priorPaused);
  assert.equal(h.state().pageCount, 1);
});
