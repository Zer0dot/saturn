// Explicit manual diagnostic: real router, dispatcher, history and SSE; only the model is scripted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {chromium} = require('playwright-core');
const {loadManifest, identity, validateResults, observeBrowserErrors} = require('./ui-runtime-profile.cjs');
const {withResponse} = require('./ui-observe-response.cjs');
const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
const root = path.resolve(__dirname, '..');
const manifest = loadManifest(process.env.UI_RUNTIME_MANIFEST, root,
  execFileSync('git', ['rev-parse', 'HEAD'], {cwd:root, encoding:'utf8'}).trim());
assert.equal(manifest.profile, 'asks');
const base = new URL(process.env.UI_RUNTIME_URL);
assert.equal(base.hostname, '127.0.0.1', 'disposable loopback gateway only');
const output = path.resolve(process.env.UI_RUNTIME_EVIDENCE);
const container = process.env.UI_RUNTIME_PROVIDER_CONTAINER;
assert.match(container, /^saturn-ui-regression-[a-f0-9]{12}$/, 'owned disposable runtime only');
const question = 'UI lifecycle asks first question.';
const followup = 'UI lifecycle asks followup question.';
const publicText = 'Ask snapshot public sentinel.';
const laterText = 'Receiver text published after the Ask snapshot.';
const reply = text => 'Runtime reply retained for: ' + text;
const textOf = row => typeof row.content === 'string' ? row.content :
  (Array.isArray(row.content) ? row.content : [row.content])
    .map(part => part?.Text || part?.text || '').join('\n');
async function until(read, predicate, label, timeout = 15000) {
  const deadline = Date.now() + timeout;
  do {
    const value = await read();
    if (predicate(value)) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  } while (Date.now() < deadline);
  throw new Error('Timed out: ' + label);
}
(async () => {
  const checks = [], failures = [], errors = [], requests = [], owned = [];
  const runIdentity = identity(manifest);
  const write = (name, value) => fs.writeFileSync(path.join(output, name), JSON.stringify(value, null, 2));
  const record = complete => write('check-results.json', {...runIdentity, complete, checks, failures, errors});
  assert(!fs.existsSync(path.join(output, 'check-results.json')), 'fresh browser output required');
  const browser = await chromium.launch({headless:true,
    ...(process.env.CHROMIUM_PATH ? {executablePath:process.env.CHROMIUM_PATH} : {})});
  const errorDiagnostics = observeBrowserErrors(browser, errors);
  const context = await browser.newContext({viewport:{width:1440, height:900}, reducedMotion:'reduce',
    recordVideo:{dir:output, size:{width:1440, height:900}}});
  await context.addInitScript(() => {
    if (location.protocol === 'http:' || location.protocol === 'https:') {
      localStorage.setItem('saturn_viz_tutorial_v2', JSON.stringify({completed:true}));
    }
  });
  const page = await context.newPage();
  page.on('request', request => {
    const url = new URL(request.url());
    if (request.method() === 'POST' && url.pathname.startsWith('/api/v1/agents'))
      requests.push({method:'POST', path:url.pathname});
  });
  const api = async (method, endpoint, data) => {
    const response = await context.request.fetch(new URL('/api/v1/' + endpoint, base).href,
      {method, data, headers:{Origin:base.origin}});
    assert(response.ok(), `${method} ${endpoint}: ${response.status()} ${await response.text()}`);
    return response.status() === 204 ? null : response.json();
  };
  const history = id => api('GET', `agents/${id}/history?limit=200&order=asc`);
  const listed = async () => (await api('GET', 'agents')).map(row => row.id).sort();
  const create = async title => {
    const agent = await api('POST', 'agents', {title});
    assert(agent.id); owned.push(agent.id); return agent;
  };
  const open = async id => {
    const url = new URL(base); url.searchParams.set('ui-production', '1'); url.hash = 'saturn/chat/' + id;
    // page.goto with only a changed hash is a same-document navigation. A fresh
    // document ensures bootstrap sees API-created agents, not a stale graph.
    await page.goto('about:blank');
    await page.goto(url.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator(`[data-conversation-id="production-history-${id}"]`).waitFor();
    await page.locator('textarea.cv-composer-text').waitFor();
    assert.equal(new URL(page.url()).hash, '#saturn/chat/' + id, 'requested target is selected');
  };
  const card = text => page.locator('.cv-transcript [data-exchange-id]').filter({hasText:text}).first();
  const shot = name => page.screenshot({path:path.join(output, name + '.png')});
  const modelRequests = () => execFileSync('docker', ['exec', container, 'cat', process.env.UI_RUNTIME_PROVIDER_REQUEST_LOG],
    {encoding:'utf8', maxBuffer:16*1024*1024}).trim().split('\n').filter(Boolean).map(line => JSON.parse(line));
  const admitted = marker => modelRequests().filter(row => row.marker === marker && !row.phase);
  const release = () => execFileSync('docker', ['exec', container, '/usr/bin/python3', '-c',
    "from urllib.request import Request,urlopen; r=urlopen(Request('http://127.0.0.1:18765/__asks/release',data=b'',method='POST'),timeout=5); assert r.status==204"],
    {encoding:'utf8', timeout:10000});
  const submitted = text => response => {
    const request = response.request();
    if (request.method() !== 'POST' || !new URL(response.url()).pathname.startsWith('/api/v1/agents/')) return false;
    try { return request.postDataJSON()?.question === text; } catch { return false; }
  };
  const check = async (name, action) => {
    try { await action(); checks.push({name, passed:true}); console.log('PASS ' + name); }
    catch (error) { checks.push({name, passed:false, error:error.message}); failures.push({name,error:error.stack}); }
    finally { record(false); }
  };
  let receiver, initial, second, promoted, initialListed;
  try {
    await api('POST', 'operator/session', {token:process.env.UI_RUNTIME_OPERATOR_TOKEN});
    await api('POST', 'login', {display_name:'UI lifecycle tester', existing:true});
    await api('POST', 'provider-keys', {provider:'moonshot', value:'ui-regression-non-production-gate-key'});
    receiver = await create('UI Ask snapshot receiver');
    initialListed = await listed();
    await open(receiver.id);
    await check('human Ask snapshots active public context without interrupting the receiver', async () => {
      await api('POST', `agents/${receiver.id}/inbox`, {payload:'UI lifecycle asks receiver.'});
      try {
        await until(() => page.locator('.cv-transcript').innerText(), value => value.includes(publicText), 'active public receiver text');
        const heldStatus = (await api('GET', `agents/${receiver.id}`)).status;
        assert(!['idle','terminated','errored'].includes(heldStatus), 'receiver must still be active');
        const input = page.locator('textarea.cv-composer-text');
        await input.fill('/ask ' + question);
        const response = await withResponse(page, submitted(question), () => input.press('Enter'));
        assert(response.ok(), 'Ask admission'); initial = await response.json();
        assert(initial.exchange_id && initial.fork_id && initial.callback_id, 'stable exchange and hidden round identities');
        assert.equal(initial.exchange_id, initial.callback_id, 'exchange identity is the root callback');
        await until(() => card(question).innerText(), value => value.includes(reply(question)), 'initial answer in the actual card');
        assert.equal((await api('GET', `agents/${receiver.id}`)).status, heldStatus, 'Ask never interrupts the receiver');
        const wire = admitted(question); assert.equal(wire.length, 1);
        assert(JSON.stringify(wire[0].request.messages).includes(publicText), 'fork sees already-published active text');
        assert(!JSON.stringify(wire[0].request.messages).includes(laterText), 'fork cannot see future parent output');
        assert.deepEqual(await listed(), initialListed, 'internal Ask round is never listed');
        await shot('asks-01-answered');
      } finally { release(); }
      await until(() => history(receiver.id), rows => rows.some(row => textOf(row).includes(laterText)), 'uninterrupted receiver finishes');
      assert.equal(admitted('UI lifecycle asks receiver.').length, 1, 'receiver was not restarted');
      assert(!(await history(receiver.id)).some(row => textOf(row).includes(question)), 'side question is absent from receiver history');
    });
    await check('Continue here retains the frozen side history without listing a fork', async () => {
      const route = page.url(), input = page.locator('textarea.cv-composer-text');
      await input.fill('Unrelated receiver draft');
      await card(question).getByRole('button', {name:'Continue here', exact:true}).click();
      const editor = card(question).getByRole('textbox', {name:'Follow-up side question', exact:true});
      await editor.waitFor(); await shot('asks-02-followup-editor');
      await editor.fill(followup);
      const response = await withResponse(page, submitted(followup), () => editor.press('Enter'));
      assert(response.ok()); second = await response.json();
      assert.equal(second.exchange_id, initial.exchange_id); assert.notEqual(second.fork_id, initial.fork_id);
      await until(() => card(question).innerText(), value => value.includes(reply(followup)), 'second answer in the same card');
      assert.equal(page.url(), route); assert.equal(await input.inputValue(), 'Unrelated receiver draft');
      assert.equal(await card(question).getAttribute('data-exchange-id'), initial.exchange_id);
      const exchange = await api('GET', `agents/${initial.fork_id}/ask-exchange`);
      assert.equal(exchange.exchange_id, initial.exchange_id);
      assert.equal(exchange.root_callback_id, initial.callback_id);
      assert.equal(exchange.target_id, receiver.id);
      assert.equal(exchange.latest_fork_id, second.fork_id);
      assert.deepEqual(exchange.turns.map(turn => turn.question), [question, followup]);
      assert.deepEqual(await listed(), initialListed, 'followup never creates a listed conversation');
      const wire = admitted(followup); assert.equal(wire.length, 1);
      const text = JSON.stringify(wire[0].request.messages);
      for (const retained of [publicText, question, reply(question), followup]) assert(text.includes(retained), 'retained side context: ' + retained);
      assert(!text.includes(laterText), 'followup uses frozen initial context, not the now-completed parent');
      assert(!(await history(receiver.id)).some(row => textOf(row).includes(followup)), 'followup is not sent to receiver');
      await page.reload(); await page.locator('[data-production-ui="opt-in"]').waitFor();
      await until(() => card(question).innerText(), value => value.includes(reply(question)) && value.includes(reply(followup)), 'both rounds hydrate after reload');
      await shot('asks-03-two-rounds');
    });
    await check('explicit promotion creates one persistent same-level conversation', async () => {
      const route = page.url();
      const response = await withResponse(page, response => response.request().method() === 'POST' &&
        new URL(response.url()).pathname.endsWith('/continue'),
        () => card(question).getByRole('button', {name:'Continue in new agent', exact:true}).click());
      assert(response.ok()); promoted = await response.json(); assert(promoted.id); owned.push(promoted.id);
      await card(question).getByRole('button', {name:/Continued as/}).waitFor();
      assert.equal(page.url(), route, 'source route stays selected until the explicit link is clicked');
      assert.deepEqual(await listed(), [...initialListed, promoted.id].sort());
      assert(!promoted.ephemeral_parent_id, 'promotion is a persistent same-level conversation');
      assert.equal(promoted.parent_id ?? null, receiver.parent_id ?? null);
      assert.equal(requests.filter(row => row.path.endsWith('/continue')).length, 1);
      const retained = JSON.stringify(await history(promoted.id));
      for (const text of [question, reply(question), followup, reply(followup)]) assert(retained.includes(text), 'promoted history retains: ' + text);
      await shot('asks-04-promoted-link');
      await card(question).getByRole('button', {name:/Continued as/}).click();
      await until(() => page.url(), value => new URL(value).hash === '#saturn/chat/' + promoted.id, 'explicit promotion navigation');
      await page.locator(`[data-conversation-id="production-history-${promoted.id}"]`).waitFor();
      await until(() => page.locator('.cv-transcript').innerText(), value => value.includes(reply(question)) && value.includes(reply(followup)), 'promoted conversation renders both rounds');
      // Prior Q/A must remain actual conversation bubbles, not raw history
      // available only by opening runtime-update disclosures.
      for (const text of [question, followup]) {
        assert.equal(await page.locator('.cv-transcript .cv-human').filter({hasText:text}).count(), 1,
          'promoted side question is a normal human message: ' + text);
        assert.equal(await page.locator('.cv-transcript .cv-assistant').filter({hasText:reply(text)}).count(), 1,
          'promoted side answer is a normal assistant message: ' + text);
      }
      await shot('asks-05-promoted-conversation');
    });
    await check('agent Ask supports local continuation without another callback to its asker', async () => {
      const target = await create('UI Ask active agent receiver');
      const asker = await create('UI Ask agent asker');
      const visible = await listed(), receiverRequests = admitted('UI lifecycle asks receiver.').length;
      let callback;
      await open(target.id);
      await api('POST', `agents/${target.id}/inbox`, {payload:'UI lifecycle asks receiver.'});
      try {
        await until(() => page.locator('.cv-transcript').innerText(), value => value.includes(publicText), 'active a2a receiver text');
        const heldStatus = (await api('GET', `agents/${target.id}`)).status;
        assert(!['idle','terminated','errored'].includes(heldStatus), 'a2a receiver is still active');
        await api('POST', `agents/${asker.id}/inbox`, {payload:`UI lifecycle asks a2a target:${target.id}.`});
        const asked = await until(() => api('GET', `agents/${target.id}/asked-questions?limit=100&offset=0`),
          rows => rows.some(row => row.question === 'UI lifecycle asks a2a question.' && row.status === 'fulfilled'), 'real agent Ask answered');
        const round = asked.find(row => row.question === 'UI lifecycle asks a2a question.');
        const exchange = await api('GET', `agents/${round.to_agent}/ask-exchange`);
        assert.equal(exchange.target_id, target.id, 'title-based Ask resolves the owned recipient UUID');
        assert.equal(exchange.root_callback_id, round.id, 'native callback belongs to that exchange');
        assert.equal(round.asker.id, asker.id, 'real agent is the original requester');
        callback = round.id;
        assert.equal((await api('GET', `agents/${target.id}`)).status, heldStatus, 'agent Ask never interrupts its receiver');
        const wire = admitted('UI lifecycle asks a2a question.'); assert.equal(wire.length, 1);
        const snapshot = JSON.stringify(wire[0].request.messages);
        assert(snapshot.includes(publicText), 'agent fork sees published active text');
        assert(!snapshot.includes(laterText), 'agent fork cannot see future receiver output');
        assert.deepEqual(await listed(), visible, 'agent Ask round is never listed');
      } finally { release(); }
      await until(() => history(target.id), rows => rows.some(row => textOf(row).includes(laterText)), 'uninterrupted a2a receiver finishes');
      assert.equal(admitted('UI lifecycle asks receiver.').length, receiverRequests + 1, 'a2a receiver was not restarted');
      const deliveries = rows => rows.filter(row => /Type:\s*CallbackResponse/.test(textOf(row)) && textOf(row).includes(callback));
      await until(() => history(asker.id), rows => deliveries(rows).length === 1, 'original asker receives its initial callback');
      await until(() => api('GET', `agents/${asker.id}`), agent => agent.status === 'idle', 'original asker finishes its callback turn');
      await open(target.id);
      const activity = page.locator('.cv-activity').filter({hasText:'UI lifecycle asks a2a question.'}).first();
      await activity.waitFor({state:'attached'});
      if (await activity.getAttribute('open') === null) await activity.locator(':scope > summary').click();
      const event = activity.locator('details.cv-ask').filter({hasText:'UI lifecycle asks a2a question.'}).first();
      if (await event.count() && await event.getAttribute('open') === null) await event.locator(':scope > summary').click();
      await activity.getByRole('button', {name:'View Ask', exact:true}).first().click();
      await until(() => card('UI lifecycle asks a2a question.').innerText(), value => value.includes(reply('UI lifecycle asks a2a question.')), 'agent exchange opens');
      const before = await listed();
      await card('UI lifecycle asks a2a question.').getByRole('button', {name:'Continue here', exact:true}).click();
      const editor = card('UI lifecycle asks a2a question.').getByRole('textbox', {name:'Follow-up side question', exact:true});
      const text = 'UI lifecycle asks a2a human followup.'; await editor.fill(text);
      const response = await withResponse(page, submitted(text), () => editor.press('Enter')); assert(response.ok());
      await until(() => card('UI lifecycle asks a2a question.').innerText(), value => value.includes(reply(text)), 'human followup to agent exchange');
      assert.deepEqual(await listed(), before, 'agent-exchange followup remains hidden');
      const wire = admitted(text); assert.equal(wire.length, 1);
      const retained = JSON.stringify(wire[0].request.messages);
      for (const value of [publicText, 'UI lifecycle asks a2a question.', reply('UI lifecycle asks a2a question.'), text])
        assert(retained.includes(value), 'agent side history retained: ' + value);
      assert(!retained.includes(laterText), 'agent followup also retains the initial active snapshot');
      assert(!(await history(target.id)).some(row => textOf(row).includes(text)), 'agent-exchange followup does not reach receiver history');
      assert.equal(deliveries(await history(asker.id)).length, 1, 'human followup does not notify original agent asker again');
      await shot('asks-06-agent-exchange');
    });
    await check('Ask lifecycle has no uncaught browser error', async () => assert.deepEqual(errors, []));
  } catch (error) { failures.push({name:'Ask setup or lifecycle', error:error.stack}); }
  finally {
    try { release(); } catch (error) { failures.push({name:'release held model', error:error.message}); }
    try {
      const result = await cleanupAgents({request:context.request, baseURL:base.href, ids:owned});
      write('asks-cleanup.json', result); failures.push(...result.failures);
    } catch (error) { failures.push({name:'owned agent cleanup', error:error.message}); }
    try {
      await shot('asks-final');
      write('browser.json', {...runIdentity, checks, failures, errors, errorDiagnostics, requests,
        receiver, initial, second, promoted, visible:await page.locator('body').innerText()});
    } catch (error) { failures.push({name:'final browser capture', error:error.message}); }
    try { await context.close(); } catch (error) { failures.push({name:'context close', error:error.message}); }
    try { await browser.close(); } catch (error) { failures.push({name:'browser close', error:error.message}); }
  }
  record(true);
  validateResults(manifest, {...runIdentity, complete:true, checks, failures, errors});
  console.log('PASS focused Ask runtime lifecycle');
})().catch(error => {console.error(error); process.exitCode = 1;});
