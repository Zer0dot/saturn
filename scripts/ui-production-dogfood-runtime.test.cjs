const assert = require('node:assert/strict');
const {test} = require('node:test');
const {historyAskTimeline} = require('./ui-production-dogfood-runtime.cjs');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {runNext16Conversation} = require('./ui-production-next16-conversation-runtime.cjs');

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

const conversationCases = {
  reset: 'next16 legacy reset confirmation stays usable and explicit (#313)',
  growth: 'next16 composer growth keeps bottom-follow and preserves reading (#394)',
  link: 'next16 agent chat link navigates live and from retained history (#418)',
  cap: 'next16 100 tool rounds end in a runtime origin notice (#353)',
  simple: 'next16 activity shows the task description instead of a bare count (#316 simple)',
  grouped: 'next16 grouped activity keeps bounded labels and an exact N more (#316 grouped)',
  long: 'next16 long task description is truncated to 64 graphemes (#316 long)',
};

// Run selected real driver cases; these doubles model transport/selection, not feature coverage.
const conversationHarness = (t, selectedCases, options = {}) => {
  const output = fs.mkdtempSync(path.join(os.tmpdir(), 'saturn-next16-driver-'));
  t.after(() => fs.rmSync(output, {recursive: true, force: true}));
  const base = 'http://127.0.0.1:4321';
  const agent = {id: 'host', status: 'idle'};
  const agents = new Map([['host', agent], ['foreign', {id: 'foreign', status: 'idle'}]]);
  const histories = new Map(), events = [], outcomes = [];
  const terminateCounts = new Map();
  let selected = agent.id, owner = 'conversation:' + selected;
  let url = base + '/?ui-production=1#saturn/chat/' + selected;
  let expanded = false, draft = '', creates = 0;
  const response = (status, body) => ({status: () => status, text: async () => JSON.stringify(body)});
  const request = {fetch: async (href, init) => {
    const target = new URL(href);
    assert.equal(target.origin, base);
    assert.equal(init.headers.Origin, base);
    const match = /^\/api\/v1\/agents\/([^/]+)(\/terminate)?$/.exec(target.pathname);
    assert(match, 'only canonical cleanup transport is expected: ' + target.pathname);
    const id = decodeURIComponent(match[1]), current = agents.get(id);
    assert(current, 'cleanup identity exists: ' + id);
    assert.notEqual(id, 'host');
    assert.notEqual(id, 'foreign');
    if (init.method === 'GET') {
      assert.equal(match[2], undefined);
      events.push(`canonical:${id}:${current.status}`);
      return response(200, current);
    }
    assert.equal(init.method, 'POST');
    assert.equal(match[2], '/terminate');
    const count = (terminateCounts.get(id) || 0) + 1;
    terminateCounts.set(id, count);
    if (options.cleanupFails) {
      events.push(`terminate:${id}:500`);
      return response(500, {error: 'workspace cleanup blocked'});
    }
    current.status = 'terminated';
    const pending = options.pendingCleanup && count === 1;
    events.push(`terminate:${id}:${pending ? 202 : 200}`);
    return response(pending ? 202 : 200, {terminated: true, workspace_cleaned: !pending});
  }};
  const locator = selector => {
    const match = /^\.ui-shell-agent-row\[data-agent-id="([^"]+)"\]$/.exec(selector);
    const target = match?.[1];
    const node = {
      first: () => node,
      last: () => node,
      locator,
      waitFor: async () => { if (target) assert(agents.has(target), 'sidebar target exists'); },
      getAttribute: async name => {
        if (selector === '.ui-shell-collapse' && name === 'aria-expanded') return String(expanded);
        assert.equal(selector, '.cv-composer-text');
        assert.equal(name, 'data-composer-owner');
        return owner;
      },
      fill: async value => { assert.equal(selector, '.cv-composer-text'); draft = value; },
      innerText: async () => {
        assert.equal(selector, 'summary');
        return options.summary || 'Inspect synthetic files';
      },
      click: async () => {
        if (target) {
          events.push('select:' + target);
          if (options.navigationFails?.(target)) throw new Error('fixture navigation failed: ' + target);
          selected = target;
          if (!options.staleOwner?.(target)) owner = 'conversation:' + target;
          url = base + '/?ui-production=1#saturn/chat/' + target;
          return;
        }
        assert.equal(selector, '.cv-send');
        histories.set(selected, [
          {role: 'user', origin: 'user', seq: 1, message_id: selected + '-message', content: draft},
          {role: 'assistant', origin: 'agent', seq: 2, message_id: selected + '-reply', content: 'Runtime reply retained for: ' + draft},
          ...(options.taskDescription ? [{role: 'assistant', origin: 'agent', seq: 3,
            content: [{ToolCall: {task_description: options.taskDescription}}]}] : []),
        ]);
      },
    };
    return node;
  };
  const page = {
    url: () => url,
    viewportSize: () => ({width: 1440, height: 1000}),
    setViewportSize: async () => {},
    locator,
    getByRole: (role, spec) => {
      assert.equal(role, 'button');
      assert.deepEqual(spec, {name: 'Expand sidebar', exact: true});
      return {click: async () => { expanded = true; events.push('expand'); }};
    },
    goto: async href => { url = href; events.push('same-document-goto'); },
    waitForRequest: async predicate => {
      const request = {method: () => 'POST', url: () => `${base}/api/v1/agents/${selected}/priority`};
      assert(predicate(request));
      return request;
    },
    screenshot: async spec => {
      assert.equal(path.dirname(spec.path), output);
      assert.equal(spec.animations, 'disabled');
      events.push('screenshot:' + selected);
    },
  };
  const api = async (method, endpoint, body) => {
    if (method === 'POST' && endpoint === 'agents') {
      creates++;
      events.push('create:' + creates);
      if (creates === options.failCreate) throw new Error('second create failed');
      const created = {id: 'fixture-' + creates, title: body.title, status: 'idle'};
      agents.set(created.id, created);
      return created;
    }
    const history = /^agents\/([^/]+)\/history\?limit=400&order=asc$/.exec(endpoint);
    if (method === 'GET' && history) return histories.get(history[1]) || [];
    throw new Error('unexpected API call: ' + method + ' ' + endpoint);
  };
  const until = async (read, predicate, label) => {
    const value = await read();
    assert(predicate(value), label);
    events.push('observed:' + label);
    return value;
  };
  const check = async (name, action) => {
    if (!selectedCases.includes(name)) return;
    events.push('case:' + name);
    try { await action(); outcomes.push({name, passed: true}); }
    catch (error) { outcomes.push({name, passed: false, error}); }
  };
  return {page, agents, events, outcomes, run: () => runNext16Conversation({
    page, context: {request}, api, check, until, agent, output, awaitProcessed: async id => {
      assert.equal(id, selected + '-message');
    },
  }), owner: () => owner};
};

const retiredBeforeNextCreate = (harness, id, nextCreate) => {
  const reconciled = harness.events.indexOf(`terminate:${id}:200`);
  assert(reconciled >= 0, 'workspace cleanup is reconciled, not only a 202');
  assert(reconciled < harness.events.indexOf('create:' + nextCreate), 'case retires before next allocation');
  assert(harness.events.slice(reconciled).includes(`canonical:${id}:terminated`));
};

test('next16 real driver selects exact sidebar IDs and canonically retires successful cases before allocation', async t => {
  const h = conversationHarness(t, [conversationCases.simple, conversationCases.grouped], {
    pendingCleanup: true, navigationFails: id => id === 'fixture-2',
  });
  await h.page.goto('http://127.0.0.1:4321/?ui-production=1#saturn/chat/foreign');
  assert.equal(h.owner(), 'conversation:host', 'same-document hash goto does not select');
  await h.run();
  assert.equal(h.outcomes[0].passed, true);
  assert.equal(h.outcomes[1].passed, false);
  assert(h.events.includes('select:fixture-1'));
  assert(h.events.includes('observed:composer patched for fixture-1'));
  assert(h.events.includes('terminate:fixture-1:202'));
  retiredBeforeNextCreate(h, 'fixture-1', 2);
  assert.equal(h.agents.get('fixture-2').status, 'terminated');
  assert.equal(h.owner(), 'conversation:host');
  assert.equal(h.events.at(-2), 'observed:composer patched for host');
  assert.equal(h.events.at(-1), 'observed:restored host conversation');
});

test('next16 real driver retires navigation failures and restores the host before the next case', async t => {
  const h = conversationHarness(t, [conversationCases.reset, conversationCases.growth], {
    navigationFails: id => id !== 'host',
  });
  await h.run();
  assert.equal(h.outcomes.length, 2);
  assert(h.outcomes.every(result => !result.passed && /fixture navigation failed/.test(result.error.message)));
  retiredBeforeNextCreate(h, 'fixture-1', 2);
  assert.equal(h.agents.get('fixture-2').status, 'terminated');
  assert.equal(h.owner(), 'conversation:host');
});

test('next16 real driver retires a partial two-agent setup before the next allocation', async t => {
  const h = conversationHarness(t, [conversationCases.link, conversationCases.cap], {
    failCreate: 2, navigationFails: id => id !== 'host',
  });
  await h.run();
  assert.match(h.outcomes[0].error.message, /second create failed/);
  retiredBeforeNextCreate(h, 'fixture-1', 3);
  assert.equal(h.agents.has('fixture-2'), false, 'failed creation never invents a cleanup identity');
  assert.equal(h.agents.get('fixture-3').status, 'terminated');
  assert.equal(h.owner(), 'conversation:host');
});

test('next16 real driver keeps body and strict owner failures red while isolating subsequent cases', async t => {
  const h = conversationHarness(t, [conversationCases.simple, conversationCases.grouped], {
    summary: 'wrong task description', staleOwner: id => id === 'fixture-2',
  });
  await h.run();
  assert.match(h.outcomes[0].error.message, /summary is the 64-grapheme task description/);
  assert.match(h.outcomes[1].error.message, /composer patched for fixture-2/);
  retiredBeforeNextCreate(h, 'fixture-1', 2);
  assert.equal(h.agents.get('fixture-2').status, 'terminated');
  assert.equal(h.owner(), 'conversation:host');
});

test('next16 real driver surfaces cleanup failures and stops allocation despite a swallowing root check', async t => {
  const h = conversationHarness(t, [conversationCases.reset, conversationCases.growth], {
    cleanupFails: true, navigationFails: id => id !== 'host',
  });
  await assert.rejects(h.run(), error => {
    assert.match(error.message, /fixture navigation failed: fixture-1/);
    assert.match(error.message, /workspace cleanup blocked/);
    assert.deepEqual(error.created, ['fixture-1']);
    return true;
  });
  assert.equal(h.outcomes.length, 1);
  assert.equal(h.outcomes[0].passed, false);
  assert.equal(h.events.includes('create:2'), false);
  assert(h.events.filter(event => event === 'terminate:fixture-1:500').length >= 2, 'outer failsafe retries owned cleanup');
  assert.equal(h.owner(), 'conversation:host');
});

const {canonicalScrollAnchor, waitOwnedHuman, settledDisclosure, heldPriorityHuman, priorityRequests, hydratedPeerDetail, sendOwnedHumanControl} =
  require('./ui-production-next16-conversation-runtime.cjs');
const vm = require('node:vm');

test('next16 actual scroll helper selects only a fully visible canonical assistant paragraph and keeps identity', () => {
  const paragraph = 'Next16 scroll 4 paragraph 03. Synthetic reading anchor.';
  const entry = {dataset: {entryId: 'history-42'}, innerText: 'canonical full entry'};
  const node = (text, top, bottom, own = entry) => ({textContent: text, closest: () => own,
    getBoundingClientRect: () => ({top, bottom, height: bottom - top})});
  const canonical = [{seq: 42, text: paragraph}];
  const foot = {getBoundingClientRect: () => ({top: 100, bottom: 600}), querySelectorAll: selector => {
    assert.equal(selector, '.cv-assistant p');
    return [node('UI lifecycle next16 scroll 4.', 145, 160),
      node(paragraph, 120, 145), node(paragraph, 180, 210, {dataset: {entryId: 'wrong'}}),
      node(paragraph, 220, 250)];
  }};
  assert.deepEqual(canonicalScrollAnchor(foot, canonical), {entryId: 'history-42', entryText: 'canonical full entry',
    paragraph, offset: 120});
  assert.equal(canonicalScrollAnchor(foot, [{seq: 99, text: paragraph}]), null);
});

const ownedPage = ({id = 'recipient', messageId = 'owned-id', count = 1, owner = 'conversation:recipient', queue = 0} = {}) => ({
  url: () => 'http://127.0.0.1/#saturn/chat/' + id,
  evaluate: async callback => {
    const humans = Array.from({length: typeof count === 'function' ? count() : count}, () => ({dataset: {messageId}}));
    const entries = humans.map(() => ({dataset: {entryId: messageId}}));
    const document = {querySelector: selector => {
      if (selector === '.cv-composer-text') return {getAttribute: () => owner};
      if (selector === '.cv-transcript') return {id: 'production-history-' + id};
      throw new Error('unexpected hydration selector: ' + selector);
    }, querySelectorAll: selector => {
      if (selector === '.cv-human[data-message-id]') return humans;
      if (selector === '.cv-entry[data-entry-id]') return entries;
      if (selector === '[aria-busy="true"], .cv-loading') return [];
      throw new Error('unexpected hydration diagnostic selector: ' + selector);
    }};
    return vm.runInNewContext('(' + callback.toString() + ')()', {
      document, location: {hash: '#saturn/chat/' + id}, window: {lifecycle: {events: []}},
    });
  },
  locator: selector => ({
    getAttribute: async name => selector === '.cv-composer-text' ? owner : 'production-history-' + id,
    count: async () => {
      if (selector === '.cv-queue .cv-queue-item') return queue;
      assert.equal(selector, `.cv-transcript .cv-human[data-message-id="${messageId}"]`);
      return typeof count === 'function' ? count() : count;
    },
  }),
});
const readOnce = async (read, predicate, label) => {
  const value = await read(); assert(predicate(value), label); return value;
};

const finiteReads = async (read, predicate, label) => {
  for (let n = 0; n < 3; n++) { const value = await read(); if (predicate(value)) return value; }
  throw new Error(label);
};
const peerDetailPage = (options = {}) => {
  let reads = 0, opens = 0;
  const page = ownedPage({count: () => ++reads > (options.initialEmpty ? 1 : 0) ? 1 : 0, ...options});
  const parent = {tagName: 'DETAILS', parentElement: null, closest: () => parent};
  Object.defineProperty(parent, 'open', {set: () => opens++, get: () => opens > 0});
  const node = {isConnected: true, parentElement: null,
    closest: selector => selector === 'details' ? parent : {dataset: {entryId: 'activity-peer'}}};
  const window = {lifecycle: {events: []}}, document = {querySelectorAll: selector => {
    assert.equal(selector, '[aria-busy="true"], .cv-loading'); return [];
  }};
  const handle = {evaluate: async fn => vm.runInNewContext('(' + fn.toString() + ')(node)', {node, window, document}),
    getAttribute: async name => { assert.equal(name, 'aria-label'); return 'sender:title'; },
    isVisible: async () => {
      if (options.replaced) window.next16DetailNodes.delete(node);
      return node.isConnected && parent.open;
    }};
  const raw = {waitFor: async spec => {
    assert.deepEqual(spec, {state: 'attached', timeout: 15000});
    if (options.attached === false) throw new Error('detail never attached');
  }, elementHandle: async () => handle};
  const original = page.locator;
  page.locator = selector => {
    if (selector !== '.cv-transcript .cv-activity-detail') return original(selector);
    return {filter: spec => {
      assert.deepEqual(spec, {hasText: 'exact peer payload'});
      return {last: () => raw, count: async () => options.duplicates ? 2 : 1};
    }};
  };
  return {page, handle, opens: () => opens};
};

test('next16 actual Human hydration helper waits exact ID and owner, never negative-only or generic text', async t => {
  await waitOwnedHuman({page: ownedPage(), until: readOnce, id: 'recipient', messageId: 'owned-id'});
  for (const options of [{count: 0}, {owner: 'conversation:foreign'}, {id: 'foreign'}]) {
    await assert.rejects(waitOwnedHuman({page: ownedPage(options), until: readOnce, id: 'recipient', messageId: 'owned-id'}),
      /exact owned canonical Human/);
  }
  const good = peerDetailPage({initialEmpty: true});
  const detail = await hydratedPeerDetail({page: good.page, until: finiteReads, id: 'recipient',
    messageId: 'owned-id', payload: 'exact peer payload', phase: 'after reload', capture: () => {}});
  assert.equal(detail, good.handle, 'later urgent identity checks reuse the exact opened handle');
  assert.equal(await detail.getAttribute('aria-label'), 'sender:title');
  assert.equal(good.opens(), 1);
  for (const options of [{count: 0}, {owner: 'foreign'}, {id: 'wrong'}, {attached: false}, {duplicates: true}, {replaced: true}]) {
    const bad = peerDetailPage(options); let captured = 0;
    await assert.rejects(hydratedPeerDetail({page: bad.page, until: finiteReads, id: 'recipient', messageId: 'owned-id',
      payload: 'exact peer payload', phase: 'after reload', capture: () => { captured++; throw new Error('capture unavailable'); }}));
    assert(captured > 0, 'failure capture is attempted before teardown without masking the assertion');
    assert(bad.opens() <= 1, 'no reopen-until-green on failure');
  }
  t.mock.timers.enable({apis: ['setTimeout']});
  const primary = new Error('original hydration failure');
  const untilFailure = async () => { throw primary; };
  for (const mode of ['positive', 'probe rejection', 'record rejection']) {
    const page = ownedPage(), captures = [];
    if (mode === 'probe rejection') {
      page.locator = () => ({getAttribute: async () => { throw new Error('diagnostic probe unavailable'); }});
      page.evaluate = async () => { throw new Error('diagnostic DOM unavailable'); };
    }
    await assert.rejects(waitOwnedHuman({page, until: untilFailure, id: 'recipient', messageId: 'owned-id',
      capture: data => {
        captures.push(data);
        if (mode === 'record rejection') throw new Error('diagnostic record unavailable');
      }}), error => error === primary);
    assert.equal(captures.length, 1, 'before-deadline capture is attempted exactly once');
    assert.equal(captures[0].id, 'recipient');
    assert.equal(captures[0].messageId, 'owned-id');
    if (mode === 'probe rejection') {
      assert.equal(captures[0].state, null);
      assert.equal(captures[0].dom, null);
    } else assert.equal(captures[0].state.rows, 1);
  }
  let release, started, publications = 0, propagated = false;
  const deferred = new Promise(resolve => { release = resolve; });
  const firstProbe = new Promise(resolve => { started = resolve; });
  const probes = [], page = ownedPage();
  page.locator = selector => ({
    getAttribute: async () => { probes.push(selector); started(); return await deferred; },
    count: async () => { probes.push('count'); return 1; },
  });
  page.evaluate = async () => { probes.push('DOM'); return {}; };
  const rejected = waitOwnedHuman({page, until: untilFailure, id: 'recipient', messageId: 'owned-id',
    capture: () => { publications++; }}).then(() => assert.fail('primary failure must reject'), error => {
    assert.equal(error, primary, 'the exact primary error propagates before the held probe is released');
    propagated = true;
  });
  await firstProbe;
  t.mock.timers.tick(1500);
  await rejected;
  assert.equal(propagated, true);
  assert.equal(publications, 0);
  assert.deepEqual(probes, ['.cv-composer-text']);
  release('conversation:recipient');
  for (let n = 0; n < 30; n++) await Promise.resolve();
  assert.equal(publications, 0, 'expired diagnostic never publishes after primary failure/teardown');
  assert.deepEqual(probes, ['.cv-composer-text'], 'expired first probe cannot initiate a subsequent probe');
});

test('next16 actual disclosure helper opens once and boundedly waits unchanged visibility, capturing a red replacement', async () => {
  const exercise = async replacement => {
    let opens = 0, reads = 0, captured = null;
    const parent = {tagName: 'DETAILS', parentElement: null, closest: () => parent};
    Object.defineProperty(parent, 'open', {set: () => opens++, get: () => opens > 0});
    const node = {isConnected: true, parentElement: null,
      closest: selector => selector === 'details' ? parent : {dataset: {entryId: 'activity-owned'}}};
    const window = {}, document = {querySelectorAll: () => []};
    const detail = {waitFor: async spec => assert.deepEqual(spec, {state: 'attached'}),
      evaluate: async fn => vm.runInNewContext('(' + fn.toString() + ')(node)', {node, window, document}),
      isVisible: async () => {
        reads++;
        if (replacement && reads === 2) window.next16DetailNodes.delete(node);
        return reads >= 2;
      }};
    const until = async (read, predicate, label) => {
      for (let n = 0; n < 3; n++) { const value = await read(); if (predicate(value)) return value; }
      throw new Error(label);
    };
    const action = settledDisclosure({detail, until, capture: data => { captured = data; }});
    if (replacement) await assert.rejects(action, /without replacement or reopening/);
    else await action;
    assert.equal(opens, 1, 'no reopen-until-green loop');
    assert.equal(!!captured, replacement);
  };
  await exercise(false);
  await exercise(true);
});

test('next16 actual held Human helper requires POST201 current-user PRIORITY false Errored and mounted UUID', async t => {
  const message = {id: 'owned-id', sender: {kind: 'user', id: 'current'}, urgency: 'priority', processed: false};
  const exercise = async (overrides = {}, options = {}) => {
    const row = {...message, ...overrides}, calls = [];
    const api = async (method, endpoint) => {
      calls.push(endpoint); assert.equal(method, 'GET');
      if (endpoint === 'me') return {id: 'current'};
      if (endpoint.endsWith('/inbox?include_processed=false')) return [row];
      assert.equal(endpoint, 'agents/recipient'); return {status: options.status || 'errored'};
    };
    const context = {request: {fetch: async (url, request) => {
      assert.equal(url, 'http://127.0.0.1/api/v1/agents/recipient/priority');
      assert.deepEqual(request, {method: 'POST', data: {payload: 'UI lifecycle next16 reset seed 2.'}, headers: {Origin: 'http://127.0.0.1'}});
      return {status: () => options.http || 201, json: async () => row};
    }}};
    const result = await heldPriorityHuman({context, api, page: ownedPage(options), until: readOnce,
      base: 'http://127.0.0.1', recipient: {id: 'recipient'}, payload: 'UI lifecycle next16 reset seed 2.'});
    assert.equal(calls.some(path => path.includes('/history')), false, 'held helper never waits for canonical processing');
    return result;
  };
  assert.equal((await exercise()).id, 'owned-id');
  for (const [row, options] of [[{processed: true}, {}], [{urgency: 'normal'}, {}],
    [{sender: {kind: 'agent', id: 'current'}}, {}], [{sender: {kind: 'user', id: 'other'}}, {}],
    [{}, {http: 200}], [{}, {status: 'idle'}], [{}, {count: 0}], [{}, {queue: 1}]]) {
    await assert.rejects(exercise(row, options));
  }
  t.mock.timers.enable({apis: ['setTimeout']});
  const {EventEmitter} = require('node:events');
  const payload = '[trigger:schedule:actual]\nUI lifecycle next16 pending schedule delivered.';
  const exerciseUI = async (options = {}) => {
    const emitter = new EventEmitter(), page = ownedPage(options);
    page.on = emitter.on.bind(emitter); page.off = emitter.off.bind(emitter);
    let clicked = 0, draft = '', processed = 0, captured = 0;
    const accepted = {id: 'actual-id', to_agent: 'recipient', payload, sender: {kind: 'user', id: 'current'}, ...options.message};
    const canonical = {message_id: accepted.id, seq: 2, role: 'User', origin: 'user', content: payload, ...options.canonical};
    const previous = {message_id: 'owned-id', seq: 1, role: 'User', origin: 'user', content: 'seed'};
    const response = {status: () => options.status || 201, json: async () => accepted, request: () => ({
      method: () => options.method || 'POST',
      url: () => 'http://127.0.0.1/api/v1/agents/' + (options.target || 'recipient') + '/priority',
      postDataJSON: () => ({payload: options.requestPayload || payload}),
    })};
    const original = page.locator;
    page.locator = selector => {
      if (selector === '.cv-transcript .cv-human[data-message-id="actual-id"]') return {
        count: async () => clicked && !options.newHumanMissing ? 1 : 0,
      };
      if (selector === '.cv-send') return {click: async () => {
        clicked++; assert.equal(emitter.listenerCount('response'), 1, 'observer armed before the ONE UI click');
        if (!options.missing) emitter.emit('response', response);
      }};
      if (selector === '.cv-composer-text') return {...original(selector),
        fill: async value => { draft = value; }, inputValue: async () => draft};
      return original(selector);
    };
    const action = sendOwnedHumanControl({page, id: 'recipient', positiveMessageId: 'owned-id', payload,
      expect: 'genuine reply', until: finiteReads,
      api: async (method, path) => { assert.equal(method, 'GET'); assert.equal(path, 'me'); return {id: 'current'}; },
      history: async id => {
        assert.equal(id, 'recipient');
        return clicked ? [previous, canonical, ...(options.duplicate ? [canonical] : []),
          ...(options.noReply ? [] : [{seq: 3, role: 'Assistant', origin: 'agent', content: 'genuine reply'}])] : [previous];
      },
      awaitProcessed: async id => { assert.equal(id, 'actual-id'); processed++; },
      capture: () => { captured++; if (options.captureFails) throw new Error('diagnostic unavailable'); },
    });
    // Advance only the observer deadline, under the injected test clock.
    for (let n = 0; n < 30; n++) await Promise.resolve();
    if (options.missing || options.target || options.method || options.requestPayload) t.mock.timers.tick(15001);
    try { return await action; }
    finally {
      assert(clicked <= 1, 'never retry a UI send');
      assert.equal(emitter.listenerCount('response'), 0, 'observer always detached');
      if (!Object.keys(options).length) { assert.equal(clicked, 1); assert.equal(processed, 1); assert.equal(captured, 0); }
    }
  };
  assert.equal((await exerciseUI()).row.message_id, 'actual-id');
  for (const options of [{missing: true}, {target: 'foreign'}, {method: 'PUT'}, {requestPayload: 'wrong'}, {status: 403},
    {message: {id: null}}, {message: {to_agent: 'foreign'}}, {message: {payload: 'wrong'}},
    {message: {sender: {kind: 'agent', id: 'current'}}}, {message: {sender: {kind: 'user', id: 'other'}}},
    {canonical: {message_id: 'wrong'}}, {canonical: {role: 'Assistant'}}, {canonical: {origin: 'schedule'}},
    {canonical: {seq: 1}}, {canonical: {content: payload + ' extra'}}, {duplicate: true}, {newHumanMissing: true}, {noReply: true}]) {
    await assert.rejects(exerciseUI({...options, captureFails: true}));
  }

});

test('next16 actual provider receipt selector requires accepted phase and exact unique subject, not a global marker', () => {
  const subject = {title: 'unique priority subject'};
  const request = {messages: [{role: 'system', content: "You are an agent named 'unique priority subject' in a multi-agent system."}]};
  const accepted = {phase: 'accepted', marker: 'UI lifecycle next16 priorityslow.', request};
  const log = [accepted, {...accepted, phase: 'received'}, {...accepted, request: {messages: []}},
    {...accepted, request: {messages: [{role: 'user', content: request.messages[0].content}]}}].map(JSON.stringify).join('\n');
  assert.deepEqual(priorityRequests(log, subject), [accepted]);
  assert.throws(() => priorityRequests('corrupt receipt', subject));
});

test('actual root progress helper records nested active checks and monotonic cleanup without application execution', () => {
  const source = fs.readFileSync(path.join(__dirname, 'ui-production-runtime-smoke.cjs'), 'utf8');
  const helper = source.slice(source.indexOf('function createProgress('), source.indexOf('const base = new URL'));
  const create = vm.runInNewContext('(' + helper.trim() + ')');
  let tick = 10;
  const writes = [], progress = create({now: () => tick++, write: value => writes.push(value)});
  progress.mark('parent', 'start'); progress.mark('child', 'start'); progress.mark('child', 'end');
  assert.deepEqual(Array.from(writes.at(-1).active), ['parent']);
  progress.mark('parent', 'end'); progress.mark('cleanup', 'start');
  assert.deepEqual(Array.from(writes.at(-1).active), ['cleanup']);
  assert(writes.every((row, index) => index === 0 || row.elapsedMs > writes[index - 1].elapsedMs));
  assert(writes.every(row => row.remainingProgressWindowMs === 1500000 - row.elapsedMs));
  assert(writes.every((row, index) => index === 0 || row.remainingProgressWindowMs < writes[index - 1].remainingProgressWindowMs));
  tick = 1500011;
  progress.mark('cleanup', 'end');
  assert.equal(writes.at(-1).remainingProgressWindowMs, 0, 'remaining outer window clamps at zero');
  assert.equal(writes.some(row => 'passed' in row), false, 'timing is never a synthetic PASS');
});

test('next16 actual long-label driver requires canonical producer63-plus-ellipsis, exact DOM identity and withheld tail', async t => {
  const source = ('Inspect ' + 'synthetic file details '.repeat(30)).trim();
  const expected = source.slice(0, 63) + '…';
  const good = conversationHarness(t, [conversationCases.long], {summary: expected, taskDescription: expected});
  await good.run();
  assert.equal(good.outcomes[0].passed, true);
  const wrong = conversationHarness(t, [conversationCases.long], {summary: source.slice(0, 64), taskDescription: expected});
  await wrong.run();
  assert.equal(wrong.outcomes[0].passed, false);
  assert.match(wrong.outcomes[0].error.message, /DOM label exactly matches canonical producer metadata/);
  const absent = conversationHarness(t, [conversationCases.long], {summary: expected});
  await absent.run();
  assert.match(absent.outcomes[0].error.message, /canonical producer task_description/);
});
