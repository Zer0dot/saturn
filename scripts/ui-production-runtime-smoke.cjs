// Real API/dispatcher/SSE/history; only the model provider is scripted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {loadManifest, identity, runSection, validateResults, observeBrowserErrors} = require('./ui-runtime-profile.cjs');
const manifest = loadManifest(process.env.UI_RUNTIME_MANIFEST, path.resolve(__dirname, '..'),
  execFileSync('git', ['rev-parse','HEAD'], {cwd:path.resolve(__dirname,'..'),encoding:'utf8'}).trim());
const runIdentity = identity(manifest), profile = manifest.profile;
const {chromium} = require('playwright-core');
const {withResponse} = require('./ui-observe-response.cjs');
function createProgress({now = () => Number(process.hrtime.bigint()) / 1e6, write}) {
  const origin = now(), events = [], active = [];
  const mark = (phase, state) => {
    const elapsedMs = now() - origin;
    if (state === 'start') active.push(phase);
    else { const at = active.lastIndexOf(phase); if (at >= 0) active.splice(at, 1); }
    events.push({phase, state, elapsedMs});
    write({clock: 'process.hrtime relative to Node progress construction; not launcher clock',
      elapsedMs, remainingProgressWindowMs: Math.max(0, 1500000 - elapsedMs),
      active: active.slice(), events: events.slice()});
  };
  return {mark, snapshot: () => ({active:active.slice()})};
}
const base = new URL(process.env.UI_RUNTIME_URL);
assert.equal(base.hostname, '127.0.0.1', 'disposable loopback gateway only');
const output = path.resolve(process.env.UI_RUNTIME_EVIDENCE);
fs.mkdirSync(output, {recursive: true});
assert(!fs.existsSync(path.join(output,'check-results.json')), 'fresh browser output required');
const progress = createProgress({write: value => fs.writeFileSync(path.join(output, 'browser-progress.json'), JSON.stringify(value, null, 2))});
progress.mark('browser-setup', 'start');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(read, predicate, label, timeout = 15000) {
  const end = Date.now() + timeout;
  do {
    const value = await read();
    if (predicate(value)) return value;
    await sleep(50);
  } while (Date.now() < end);
  throw new Error(`Timed out: ${label}`);
}
const bodyText = row => typeof row.content === 'string' ? row.content :
  (Array.isArray(row.content) ? row.content : [row.content])
    .map(part => part?.Text || part?.text || '').join('\n');
(async () => {
  const failures = [], requests = [], history = [], errors = [], traces = [], uploads = [], files = [], suiteReports = [], checks = [];
  const browser = await chromium.launch({headless: true,
    ...(process.env.CHROMIUM_PATH ? {executablePath: process.env.CHROMIUM_PATH} : {})});
  const errorDiagnostics = observeBrowserErrors(browser, errors, progress.snapshot);
  let globalErrorBoundaryCount = null;
  const context = await browser.newContext({viewport: {width: 1440, height: 1000},
    recordVideo: {dir: output, size: {width: 1440, height: 1000}}});
  const api = async (method, endpoint, data) => {
    const response = await context.request.fetch(new URL('/api/v1/' + endpoint, base).href,
      {method, data, headers: {Origin: base.origin}});
    assert(response.ok(), `${method} ${endpoint}: ${response.status()} ${await response.text()}`);
    return response.status() === 204 ? null : response.json();
  };
  const recordResults = complete => fs.writeFileSync(path.join(output,'check-results.json'),
    JSON.stringify({...runIdentity,complete,checks,failures,errors,errorDiagnostics,global_error_boundary_count:globalErrorBoundaryCount},null,2));
  const check = async (name, action) => {
    progress.mark(name, 'start');
    try { await action(); checks.push({name, passed:true}); console.log('PASS ' + name); }
    catch (error) {
      failures.push({name, error: error.message}); checks.push({name, passed:false, error:error.message});
      console.error('FAIL ' + name + ': ' + error.message);
    } finally {
      progress.mark(name, 'end');
      // Preserve completed case evidence even if an unrelated async harness error aborts Node.
      recordResults(false);
    }
  };
  const page = await context.newPage();
  const saveDogfoodTrace = await require('./ui-production-dogfood-runtime.cjs').lifecycleTrace(page,output);
  page.on('request', request => {
    const url = new URL(request.url());
    if (request.method() === 'POST' && /\/agents(?:\/|$)/.test(url.pathname))
      requests.push({method: request.method(), path: url.pathname, at: Date.now()});
  });
  page.on('response', async response => {
    const url = new URL(response.url());
    if (url.pathname === '/api/v1/files' && response.request().method() === 'POST') {
      uploads.push({status: response.status(), ...(response.ok() ? await response.json() : {})});
    } else if (url.pathname.startsWith('/api/v1/files/')) {
      files.push({path: url.pathname, status: response.status()});
    }
  });
  await context.addInitScript(() => {
    if (location.protocol === 'http:' || location.protocol === 'https:') {
      localStorage.setItem('saturn_viz_tutorial_v2', JSON.stringify({completed: true}));
    }
    window.lifecycle = {events: [], duplicates: [], frames: [], sampling: false};
    let observationSequence = 0;
    window.lifecycleClock = {domain:'page performance.now', timeOrigin:null, faults:0};
    try { window.lifecycleClock.timeOrigin = performance.timeOrigin; } catch { window.lifecycleClock.faults++; }
    window.lifecycleStamp = () => {
      const sequence = ++observationSequence;
      try { return {sequence, monotonicMs:performance.now()}; }
      catch { window.lifecycleClock.faults++; return {sequence, monotonicMs:null}; }
    };
    const nodes = new WeakMap();
    let serial = 0;
    const describe = selector => {
      const node = document.querySelector(selector);
      if (!node) return null;
      if (!nodes.has(node)) nodes.set(node, ++serial);
      const rect = node.getBoundingClientRect(), style = getComputedStyle(node);
      return {node: nodes.get(node), x: Math.round(rect.x), y: Math.round(rect.y),
        width: Math.round(rect.width), height: Math.round(rect.height),
        opacity: style.opacity, visibility: style.visibility, scroll: node.scrollTop};
    };
    const sample = () => {
      if (!window.lifecycle.sampling) return;
      const frame = {phase: document.querySelector('.ui-shell')?.dataset.phase,
        shell: describe('.ui-shell-conversation'), composer: describe('.cv-composer'),
        transcript: describe('.cv-transcript'),
        human: [...document.querySelectorAll('.cv-transcript .cv-human')].map(n => n.dataset.messageId),
        assistant: [...document.querySelectorAll('.cv-transcript .cv-assistant')].map(n => n.textContent),
        entries: [...document.querySelectorAll('.cv-transcript .cv-entry')].map(n => n.dataset.entryId),
        status: [...document.querySelectorAll('.cv-transcript [role=status]')].map(n => n.textContent)};
      const key = JSON.stringify(frame);
      if (window.lifecycle.lastFrame !== key) {
        window.lifecycle.lastFrame = key;
        window.lifecycle.frames.push({at: Date.now(), ...frame, diagnostic:window.lifecycleStamp()});
        window.lifecycle.frames = window.lifecycle.frames.slice(-1600);
      }
    };
    const animate = () => { sample(); requestAnimationFrame(animate); };
    requestAnimationFrame(animate);
    const Native = window.EventSource;
    window.EventSource = class extends Native {
      constructor(...args) {
        super(...args);
        for (const type of ['agent.spawned', 'message.sent', 'message.processed',
          'agent.history_updated', 'agent.stream_chunk', 'agent.stream_end', 'agent.status_changed']) {
          this.addEventListener(type, event => {
            const data = JSON.parse(event.data);
            window.lifecycle.events.push({at: Date.now(), type, id: data.id, agent_id: data.agent_id,
              status: data.status, urgency: data.urgency,
              entry: data.entry && {role: data.entry.role, from: data.entry.from,
                seq: data.entry.seq, message_id: data.entry.message_id}, diagnostic:window.lifecycleStamp()});
            window.lifecycle.events = window.lifecycle.events.slice(-200);
          });
        }
      }
    };
    window.addEventListener('DOMContentLoaded', () => {
      new MutationObserver(() => {
        sample();
        const human = [...document.querySelectorAll('.cv-transcript .cv-human[data-message-id]')]
          .map(element => element.dataset.messageId);
        const queued = [...document.querySelectorAll('.cv-queue .cv-human[data-message-id]')]
          .map(element => element.dataset.messageId);
        for (const id of queued.filter(id => human.includes(id))) {
          if (!window.lifecycle.duplicates.includes(id)) window.lifecycle.duplicates.push(id);
        }

      }).observe(document.body, {childList: true, subtree: true, characterData: true});
    });
  });
  let agent;
  const first = 'UI lifecycle first send.';
  const reply = text => 'Runtime reply retained for: ' + text;
  const transcript = () => page.locator('.cv-transcript');
  const rows = async () => {
    const result = await api('GET', `agents/${agent.id}/history?limit=100&order=asc`);
    history.splice(0, history.length, ...result.map(row => ({role: row.role, from: row.from,
      seq: row.seq, message_id: row.message_id, text: bodyText(row).slice(0, 500)})));
    return result;
  };
  const beginTrace = async label => page.evaluate(label => {
    window.lifecycle.frames = []; window.lifecycle.lastFrame = null;
    window.lifecycle.sampling = true; window.lifecycle.label = label;
  }, label);
  const endTrace = async () => {
    traces.push(await page.evaluate(() => {
      window.lifecycle.sampling = false;
      return {label: window.lifecycle.label, frames: window.lifecycle.frames, events: window.lifecycle.events};
    }));
  };
  const awaitProcessed = async id => until(() => page.evaluate(id => window.lifecycle.events.some(
    event => event.type === 'message.processed' && event.id === id), id), Boolean, 'canonical processed ' + id);
  const sendAndProcess = async (text, submit = true) => {
    if (submit) await page.locator('.cv-composer-text').fill(text);
    const response = await withResponse(page, response => response.request().method() === 'POST' &&
      new URL(response.url()).pathname === `/api/v1/agents/${agent.id}/priority`,
      async () => { if (submit) await page.locator('.cv-send').click(); });
    const message = await response.json();
    assert(message.id, 'canonical send response');
    await awaitProcessed(message.id);
    await until(rows, value => value.some(row => row.role.toLowerCase() === 'assistant' &&
      bodyText(row).includes(reply(text.split('\n')[0]))), 'provider completed ' + text);
    return message;
  };
  try {
    await api('POST', 'operator/session', {token: process.env.UI_RUNTIME_OPERATOR_TOKEN});
    await api('POST', 'login', {display_name: 'UI lifecycle tester', existing: true});
    // Config-only aliases dispatch correctly but are not listed by /models.
    // Satisfy the normal UI key gate through the real authenticated API using
    // a synthetic key for a provider with no model-discovery network requests.
    // All three default tiers still dispatch exclusively to the local mock.
    await api('POST', 'provider-keys', {provider: 'moonshot', value: 'ui-regression-non-production-gate-key'});
    const registry = await api('GET', 'models');
    assert(registry.models.some(model => model.dispatchable), 'normal UI model gate is configured');
    const url = new URL(base); url.searchParams.set('ui-production', '1');
    await page.goto(url.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.getByRole('button', {name: 'New chat', exact: true}).click();
    const input = page.locator('.cv-composer-text');
    // Delaying a real ACK lets real SSE/history overtake it; never fabricate API data.
    await page.route('**/api/v1/agents/*/priority', async route => {
      const response = await route.fetch(); await sleep(350);
      await route.fulfill({response});
    });
    await beginTrace('first-send');
    await input.fill(first);
    const created = await withResponse(page, response => response.request().method() === 'POST' &&
      new URL(response.url()).pathname === '/api/v1/agents', () => page.locator('.cv-send').click());
    agent = await created.json();
    assert(agent.id, 'actual create response supplies agent identity');
    await until(rows, value => value.some(row => bodyText(row).includes(reply(first))), 'first reply persisted');
    progress.mark('browser-setup', 'end');
    await check('one create and one composer', async () => {
      assert.equal(requests.filter(r => r.path === '/api/v1/agents').length, 1);
      assert.equal(await input.count(), 1);
    });
    await check('completed assistant reply stays visible', async () => {
      await until(() => transcript().innerText(), value => value.includes(reply(first)), 'persisted assistant in UI', 1500);
      await sleep(300);
      assert((await transcript().innerText()).includes(reply(first)));
    });
    await runSection(profile, 'full', async () => {
    await check('priority first send has no queue or duplicate', async () => {
      assert.equal(await page.locator('.cv-queue-item').count(), 0);
      assert.deepEqual(await page.evaluate(() => window.lifecycle.duplicates), []);
    });
    await check('neutral automatic agent name excludes the first message', async () => {
      assert.match(agent.title, /^Agent \d+$/);
      assert(!agent.title.includes(first));
    });
    });
    await endTrace();
    await runSection(profile, 'full', async () => {
    await page.reload();
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator('.ui-shell-agent-row').filter({hasText: agent.title}).first().click();
    await check('durable reply survives reload', async () => {
      await until(() => transcript().innerText(), value => value.includes(reply(first)), 'reply after reload', 1500);
    });

    const stableHuman = await page.locator('.cv-transcript .cv-human').first().getAttribute('data-message-id');
    await until(() => page.locator('.ui-shell-conversation').evaluate(node =>
      node.getBoundingClientRect().y), y => Math.abs(y - 92) < 0.5, 'chat selection transition settled');
    await beginTrace('existing-agent-idle-and-working-send');
    const working = 'UI lifecycle working priority first.';
    const urgent = 'UI lifecycle working priority second.';
    await input.fill(working); await page.locator('.cv-send').click();
    await until(() => page.evaluate(() => window.lifecycle.events), value =>
      value.some(event => event.type === 'agent.stream_chunk' && event.agent_id === agent.id), 'actual streaming');
    const mark = requests.length;
    await input.fill(urgent); await page.locator('.cv-send').click();
    await until(rows, value => value.some(row => bodyText(row).includes(reply(urgent))), 'working send reply persisted');
    await check('default priority stays priority while working', async () => {
      assert(requests.slice(mark).some(r => r.path === `/api/v1/agents/${agent.id}/priority`));
      assert(!requests.slice(mark).some(r => r.path === `/api/v1/agents/${agent.id}/inbox`));
      assert.deepEqual(await page.evaluate(() => window.lifecycle.duplicates), []);
    });

    await endTrace();
    await check('sending preserves earlier human row throughout rendered frames', async () => {
      const trace = traces.find(trace => trace.label === 'existing-agent-idle-and-working-send');
      assert(trace.frames.length > 3, 'frame observations captured');
      assert(trace.frames.every(frame => frame.human.includes(stableHuman)), 'previous conversation never disappears');
      assert(trace.frames.every(frame => frame.phase === 'chat'), 'existing chat never re-enters start transition');
      const bottoms = trace.frames.map(frame => frame.composer.y + frame.composer.height);
      assert(Math.max(...bottoms) - Math.min(...bottoms) <= 1, 'composer stays bottom anchored');
      const heights = trace.frames.map(frame => frame.composer.height);
      assert(Math.max(...heights) - Math.min(...heights) <= 1, 'sending status never bounces composer height');
    });
    await api('POST', 'dispatcher/pause');
    const normal = 'UI lifecycle explicitly normal send.';
    await page.getByLabel('Priority', {exact: true}).uncheck();
    await input.fill(normal);
    const normalResponse = await withResponse(page, response => response.request().method() === 'POST' &&
      new URL(response.url()).pathname === `/api/v1/agents/${agent.id}/inbox`, () => page.locator('.cv-send').click());
    const queued = await normalResponse.json();
    await until(() => page.locator('.cv-queue-item').count(), count => count === 1, 'normal message queued');
    await check('explicit normal pending message is queue-only', async () => {
      assert(!(await transcript().innerText()).includes(normal));
      assert((await page.locator('.cv-queue').innerText()).includes(normal));
    });
    await api('POST', 'dispatcher/resume');
    await until(rows, value => value.some(row => bodyText(row).includes(normal)), 'normal message enters history');
    await check('normal message leaves queue when delivered to history', async () => {
      await until(() => page.locator('.cv-queue-item').count(), count => count === 0, 'delivered queue entry removed', 500);
      assert((await transcript().innerText()).includes(normal));
      assert.deepEqual(await page.evaluate(() => window.lifecycle.duplicates), []);
    });
    await until(rows, value => value.some(row => bodyText(row).includes(reply(normal))), 'normal reply persisted');
    await check('normal history retains canonical message identity', async () => {
      const row = (await rows()).find(row => bodyText(row).includes(normal) && row.role.toLowerCase() === 'user');
      assert.equal(row.message_id, queued.id);
    });
    await page.getByLabel('Priority', {exact: true}).check();
    // Distinct identical payloads must survive successful turns, not just the
    // early user-history append. Pause creates two canonical queued identities;
    // deleting one must preserve its equal-text sibling exactly.
    await until(rows, value => value.some(row => row.role.toLowerCase()==='assistant'
      && bodyText(row).includes('Runtime reply retained for: ' + normal)), 'normal send successful reply');
    const same = 'UI lifecycle two distinct canonical messages with identical text.';
    await api('POST', 'dispatcher/pause');
    const firstTwin = await api('POST', `agents/${agent.id}/inbox`, {payload:same});
    const removedTwin = await api('POST', `agents/${agent.id}/inbox`, {payload:same});
    assert.notEqual(firstTwin.id,removedTwin.id);
    await until(() => page.locator('.cv-queue-item').count(), n=>n===2,'two equal-text queued IDs');
    await page.locator(`.cv-queue-item[data-queue-id="${removedTwin.id}"]`).getByRole('button',{name:'Remove',exact:true}).click();
    await until(() => page.locator(`.cv-queue-item[data-queue-id="${removedTwin.id}"]`).count(),n=>n===0,'removed exact ID');
    assert.equal(await page.locator(`.cv-queue-item[data-queue-id="${firstTwin.id}"]`).count(),1);
    const repliesBefore = (await rows()).filter(row=>row.role.toLowerCase()==='assistant'
      && bodyText(row).includes('Runtime reply retained for: '+same)).length;
    await api('POST', 'dispatcher/resume');
    const processed = async id => until(() => page.evaluate(id => window.lifecycle.events.some(
      event=>event.type==='message.processed' && event.id===id),id),Boolean,'canonical processed '+id);
    await processed(firstTwin.id);
    await until(rows,value=>value.filter(row=>row.role.toLowerCase()==='assistant'
      && bodyText(row).includes('Runtime reply retained for: '+same)).length===repliesBefore+1,'first identical send provider reply');
    // A second completed turn uses the exact same payload and a new canonical ID.
    const secondTwin = await api('POST', `agents/${agent.id}/inbox`, {payload:same});
    assert.notEqual(firstTwin.id,secondTwin.id);
    await processed(secondTwin.id);
    await until(rows,value=>value.filter(row=>row.role.toLowerCase()==='assistant'
      && bodyText(row).includes('Runtime reply retained for: '+same)).length===repliesBefore+2,'second identical send provider reply');
    const twins=[firstTwin,secondTwin];
    await check('distinct identical IDs both processed successfully and render once each',async()=>{
      for(const message of twins) await until(()=>page.locator(
        `.cv-transcript .cv-human[data-message-id="${message.id}"]`).count(),n=>n===1,'one canonical bubble');
      assert.equal(await page.locator(`.cv-human[data-message-id="${removedTwin.id}"]`).count(),0);
      await until(()=>page.locator('.cv-queue-item').count(),n=>n===0,'both processed IDs leave queue');
      assert.deepEqual(await page.evaluate(()=>window.lifecycle.duplicates),[]);
    });
    await page.reload();
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator('.ui-shell-agent-row').filter({hasText: agent.title}).first().click();
    await check('equal-text distinct messages survive reload', async () => {
      assert.equal((await rows()).filter(row=>row.role.toLowerCase()==='assistant' && bodyText(row).includes('Runtime reply retained for: '+same)).length,repliesBefore+2);
      for (const message of twins) await until(() => page.locator(
        `.cv-transcript .cv-human[data-message-id="${message.id}"]`).count(), n => n === 1, 'canonical bubble after reload');
    });
    const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4f4ABiBggFAA07gb9+8LqrwAAAABJRU5ErkJggg==', 'base64');
    const pdf = Buffer.from('%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n');
    const draftFiles = () => page.locator('.cv-draft-attachment');
    const imageLoaded = locator => until(() => locator.evaluateAll(images =>
      images.length > 0 && images.every(image => image.complete && image.naturalWidth > 0)), Boolean, 'actual image loaded');
    let pickerMessage, fileMessage;
    await check('picker image preview, upload wait cancellation and one automatic send', async () => {
      const label = 'UI lifecycle attachment picker.';
      let release;
      const gate = new Promise(resolve => { release = resolve; });
      await page.route('**/api/v1/files', async route => {
        const response = await route.fetch();
        await gate;
        await route.fulfill({response});
      });
      await beginTrace('picker-upload-wait-cancel-and-send');
      try {
        await input.fill(label);
        await page.locator('.cv-file-input').setInputFiles({name: 'pixel.png', mimeType: 'image/png', buffer: png});
        await until(() => draftFiles().count(), count => count === 1, 'picker draft file');
        await imageLoaded(draftFiles().locator('img'));
        assert.equal(await draftFiles().locator('progress').count(), 1);
        assert.equal(await draftFiles().locator('progress').getAttribute('value'), null, 'unmeasured upload is indeterminate, never invented 0%');
        await page.screenshot({path: path.join(output, 'picker-uploading.png')});
        const mark = requests.length;
        await page.locator('.cv-send').click();
        await page.getByText('Waiting for uploads', {exact: true}).waitFor();
        await page.locator('.cv-composer').getByRole('button', {name: 'Cancel', exact: true}).click();
        assert.equal(await input.inputValue(), label);
        assert.equal(requests.length, mark, 'cancelled upload wait sends nothing');
        await page.locator('.cv-send').click();
        await page.getByText('Waiting for uploads', {exact: true}).waitFor();
        const sent = sendAndProcess(label, false);
        release();
        pickerMessage = await sent;
        assert.equal(requests.slice(mark).filter(request => request.path.endsWith('/priority')).length, 1);
      } finally {
        release();
        await page.unroute('**/api/v1/files');
        await endTrace();
      }
      const bubble = page.locator(`.cv-transcript .cv-human[data-message-id="${pickerMessage.id}"]`);
      await imageLoaded(bubble.locator('img'));
      await bubble.getByRole('button', {name: /^Preview /}).click();
      const preview = page.getByRole('dialog');
      await imageLoaded(preview.locator('img'));
      await page.screenshot({path: path.join(output, 'sent-image-preview.png')});
      await preview.getByRole('button', {name: /^Close /}).click();
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      await page.locator('.ui-shell-agent-row').filter({hasText: agent.title}).first().click();
      await imageLoaded(bubble.locator('img'));
    });
    await check('paste image uploads and previews a real clipboard File', async () => {
      const label = 'UI lifecycle attachment paste and drop.';
      await input.fill(label);
      await input.evaluate((node, encoded) => {
        const data = new DataTransfer();
        data.items.add(new File([Uint8Array.from(atob(encoded), value => value.charCodeAt(0))], 'pasted.png', {type: 'image/png'}));
        node.dispatchEvent(new ClipboardEvent('paste', {clipboardData: data, bubbles: true, cancelable: true}));
      }, png.toString('base64'));
      await until(() => draftFiles().filter({hasText: 'Uploaded'}).count(), count => count === 1, 'pasted image uploaded');
      await imageLoaded(draftFiles().locator('img'));
    });
    await check('drop PDF failure Retry and Remove, sent cards survive reload', async () => {
      try {
      const label = 'UI lifecycle attachment paste and drop.';
      await input.fill(label);
      const existing = await draftFiles().count();
      await page.route('**/api/v1/files', route => route.abort('failed'));
      await page.locator('.cv-composer').evaluate((node, encoded) => {
        const data = new DataTransfer();
        data.items.add(new File([Uint8Array.from(atob(encoded), value => value.charCodeAt(0))], 'dropped.pdf', {type: 'application/pdf'}));
        node.dispatchEvent(new DragEvent('drop', {dataTransfer: data, bubbles: true, cancelable: true}));
      }, pdf.toString('base64'));
      await draftFiles().getByRole('button', {name: 'Retry upload', exact: true}).waitFor();
      assert(await page.locator('.cv-send').isDisabled(), 'upload failure holds the whole send');
      assert.equal(await input.inputValue(), label);
      await page.screenshot({path: path.join(output, 'drop-upload-failed.png')});
      await page.unroute('**/api/v1/files');
      await draftFiles().getByRole('button', {name: 'Retry upload', exact: true}).click();
      await until(() => draftFiles().filter({hasText: 'Uploaded'}).count(), count => count === existing + 1, 'PDF retry uploaded');
      await page.route('**/api/v1/files', route => route.abort('failed'));
      await page.locator('.cv-file-input').setInputFiles({name: 'remove.txt', mimeType: 'text/plain', buffer: Buffer.from('synthetic removal')});
      const failed = draftFiles().filter({hasText: 'remove.txt'});
      await failed.getByRole('button', {name: 'Retry upload', exact: true}).waitFor();
      await failed.getByRole('button', {name: 'Remove', exact: true}).click();
      await page.unroute('**/api/v1/files');
      assert.equal(await draftFiles().count(), existing + 1);
      fileMessage = await sendAndProcess(label);
      const bubble = page.locator(`.cv-transcript .cv-human[data-message-id="${fileMessage.id}"]`);
      if (existing > 0) await imageLoaded(bubble.locator('img'));
      await bubble.getByRole('button', {name: /^Download /}).waitFor();
      for (const [mime, bytes] of [['image/png', png], ['application/pdf', pdf]]) {
        const upload = uploads.find(upload => upload.mime_type === mime);
        assert(upload?.path, 'real upload supplies canonical path');
        const result = await context.request.get(new URL('/api/v1/files/' + upload.path.split('/').pop(), base).href);
        assert(result.ok(), 'real download available');
        assert.deepEqual(await result.body(), bytes, 'download returns uploaded bytes');
      }
      await page.screenshot({path: path.join(output, 'sent-image-and-pdf.png')});
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      await page.locator('.ui-shell-agent-row').filter({hasText: agent.title}).first().click();
      if (existing > 0) await imageLoaded(bubble.locator('img'));
      await bubble.getByRole('button', {name: /^Download /}).waitFor();
      } finally {
        await page.unroute('**/api/v1/files');
        for (let n = 0; n < 10 && await draftFiles().count(); n++) {
          await draftFiles().first().getByRole('button', {name:'Remove',exact:true}).click();
        }
      }
    });
    await check('actual provider-returned file markers render as preview and card', async () => {
      const fixture = async (name, mimeType, buffer) => {
        const existing = uploads.find(upload => upload.mime_type === mimeType);
        if (existing?.path) return existing;
        const response = await context.request.post(new URL('/api/v1/files', base).href,
          {headers: {Origin: base.origin}, multipart: {file: {name, mimeType, buffer}}});
        assert(response.ok(), 'independent actual uploaded fixture');
        const uploaded = {...await response.json(), fixture: true};
        uploads.push(uploaded); return uploaded;
      };
      const image = await fixture('artifact.png', 'image/png', png);
      const document = await fixture('artifact.pdf', 'application/pdf', pdf);
      const text = `UI lifecycle artifact markers.\n[File: ${image.path} (image/png)]\n[File: ${document.path} (application/pdf)]`;
      await sendAndProcess(text);
      const assistant = page.locator('.cv-assistant').filter({hasText: 'Runtime reply retained for: UI lifecycle artifact markers.'});
      await assistant.waitFor();
      await page.screenshot({path: path.join(output, 'agent-returned-files.png')});
      assert.equal(await assistant.locator('img').count(), 1, 'agent-returned image gets a thumbnail');
      assert.equal(await assistant.getByRole('button', {name: /^Download /}).count(), 1, 'agent-returned document gets a card');
    });
    await check('missing sent image reports unavailable after real 404', async () => {
      const missing = await sendAndProcess('UI lifecycle missing file.\n[File: ui-lifecycle-missing.png (image/png)]');
      const bubble = page.locator(`.cv-human[data-message-id="${missing.id}"]`);
      await until(() => files, values => values.some(file => file.path.endsWith('/ui-lifecycle-missing.png') && file.status === 404), 'actual missing upload 404');
      await until(() => bubble.innerText(), text => /unavailable/i.test(text), 'truthful unavailable state');
      await bubble.scrollIntoViewIfNeeded();
      await page.screenshot({path: path.join(output, 'missing-file.png')});
      assert.match(await bubble.innerText(), /unavailable/i);
    });
    await page.emulateMedia({reducedMotion: 'reduce'});
    await beginTrace('reduced-motion-existing-send');
    await sendAndProcess('UI lifecycle reduced motion send.');
    await endTrace();
    await page.emulateMedia({reducedMotion: 'no-preference'});
    await check('clear all queue is confirmed and preserves delivered history', async () => {
      await api('POST', 'dispatcher/pause');
      try {
        await api('POST', `agents/${agent.id}/inbox`, {payload: 'UI lifecycle queued clear one.'});
        await api('POST', `agents/${agent.id}/inbox`, {payload: 'UI lifecycle queued clear two.'});
        await until(() => page.locator('.cv-queue-item').count(), count => count === 2, 'two pending messages');
        const before = (await rows()).map(row => row.seq);
        await page.locator('.cv-queue').getByRole('button', {name: 'Clear all', exact: true}).click();
        const dialog = page.getByRole('dialog', {name: 'Clear queued messages', exact: true});
        assert.match(await dialog.innerText(), /callbacks may fail/i);
        await dialog.getByRole('button', {name: 'Cancel', exact: true}).click();
        assert.equal(await page.locator('.cv-queue-item').count(), 2);
        await page.locator('.cv-queue').getByRole('button', {name: 'Clear all', exact: true}).click();
        await dialog.getByRole('button', {name: 'Clear queue', exact: true}).click();
        await until(() => page.locator('.cv-queue-item').count(), count => count === 0, 'SSE removed cleared queue');
        assert.equal((await api('GET', `agents/${agent.id}/inbox`)).length, 0);
        assert.deepEqual((await rows()).map(row => row.seq), before);
      } finally { await api('POST', 'dispatcher/resume'); }
    });
    const editedText = 'UI lifecycle manually edited after rewind.';
    await check('owned Edit rewinds through checked route then prefills without rerun', async () => {
      await api('POST', 'dispatcher/pause');
      try {
        const originalText = 'UI lifecycle reduced motion send.';
        const original = (await rows()).find(row => row.role.toLowerCase() === 'user' && bodyText(row).endsWith('\n\n' + originalText));
        assert(original?.message_id);
        await api('POST', `agents/${agent.id}/inbox`, {payload: 'UI lifecycle queued before rewind.'});
        await input.fill('unsent draft that explicit confirmation replaces');
        const bubble = page.locator(`.cv-human[data-message-id="${original.message_id}"]`);
        await bubble.hover();
        await bubble.getByRole('button', {name: 'Edit', exact: true}).click();
        const dialog = page.getByRole('dialog', {name: 'Rewind to edit this message', exact: true});
        assert.match(await dialog.innerText(), /clears the queue/);
        assert.match(await dialog.innerText(), /nothing reruns automatically/);
        const mark = requests.length;
        const rewound = await withResponse(page, response => new URL(response.url()).pathname ===
          `/api/v1/agents/${agent.id}/history/${original.message_id}/rewind`,
          () => dialog.getByRole('button', {name: 'Rewind and edit', exact: true}).click());
        assert(rewound.ok(), 'sender-owned route accepted');
        await until(() => input.inputValue(), text => text === originalText, 'prefilled canonical human text');
        assert(!requests.slice(mark).some(request => /\/(?:priority|inbox)$/.test(request.path)), 'rewind never reruns');
        assert(!(await rows()).some(row => row.message_id === original.message_id));
        assert.equal((await api('GET', `agents/${agent.id}/inbox`)).length, 0);
        assert((await transcript().innerText()).includes(first));
      } finally { await api('POST', 'dispatcher/resume'); }
      await sendAndProcess(editedText);
    });
    await check('Fork From human excludes anchor and prefills new composer without sending', async () => {
      const sourceRows = await rows();
      const human = sourceRows.find(row => row.role.toLowerCase() === 'user' && bodyText(row).endsWith('\n\n' + editedText));
      assert(human?.message_id, 'edited human canonical row available');
      const entry = page.locator(`.cv-entry[data-entry-id="${human.message_id}"]`);
      await entry.locator('.cv-human').hover();
      const forkButton=entry.getByRole('button', {name:'Fork from here',exact:true});
      assert(await forkButton.evaluate(node=>{const r=node.getBoundingClientRect();return document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)?.closest('button')===node;}),'revealed Fork is the real hit target');
      await forkButton.click();
      const dialog = page.getByRole('dialog', {name: 'Fork from this message', exact: true});
      const mark = requests.length;
      const created = await withResponse(page, response => new URL(response.url()).pathname === `/api/v1/agents/${agent.id}/duplicate`,
        () => dialog.getByRole('button', {name: 'Create fork', exact: true}).click());
      const fork = await created.json();
      assert(fork.id && fork.id !== agent.id);
      await until(() => input.inputValue(), text => text === editedText, 'fork prefill');
      const forkRows = await api('GET', `agents/${fork.id}/history?limit=100&order=asc`);
      assert(!forkRows.some(row => row.message_id === human.message_id));
      assert(!forkRows.some(row => row.role.toLowerCase() === 'user' && bodyText(row).endsWith('\n\n' + editedText)));
      assert(!requests.slice(mark).some(request => /\/(?:priority|inbox)$/.test(request.path)), 'fork never sends');
      assert.deepEqual((await rows()).map(row => row.seq), sourceRows.map(row => row.seq));
      await page.locator('.ui-shell-agent-row').filter({hasText: agent.title}).first().click();
      await until(() => transcript().innerText(), text => text.includes(editedText), 'original selected again');
    });

    try {
      await require('./ui-production-sidebar-runtime.cjs').runSidebarParity({page,api,check,until,awaitProcessed,output});
      await require('./ui-production-sidebar-appearance-runtime.cjs').runSidebarAppearance({page,api,check,until,awaitProcessed,output});
    } finally {
      await check('isolated sidebar fixtures are terminated before later agent-cap scenarios',async()=>{
        const ids=['ui-sidebar-parent',...Array.from({length:18},(_,index)=>'ui-sidebar-child-'+index),...Array.from({length:18},(_,index)=>'ui-sidebar-root-'+index)];
        const result=await require('./ui-cleanup-agents.cjs').cleanupAgents({request:context.request,baseURL:base.href,ids});
        fs.writeFileSync(path.join(output,'sidebar-cleanup.json'),JSON.stringify(result,null,2));
        assert.deepEqual(result.failures,[],'only the 37 canonical disposable sidebar agents are cleaned');
        assert.equal(result.receipts.length,37);
      });
      await page.locator(`.ui-shell-agent-row[data-agent-id="${agent.id}"]`).click();
    }
    await require('./ui-production-conversation-runtime.cjs').runConversationParity({page, context, api, check, until, output, agent, uploads, sendAndProcess, rows, awaitProcessed});
    await check('navigation and reading real-runtime suite', () =>
      require('./ui-production-navigation-runtime.cjs').runNavigationParity({page, api, check, until, agent, awaitProcessed}));
    await api('POST', 'agents', {title: 'Launcher Alpha'});
    const beta = await api('POST', 'agents', {title: 'Launcher Beta'});
    await page.locator('.ui-shell-agent-row').filter({hasText:'Launcher Beta'}).waitFor();
    await page.locator('.ui-shell-main').click({position:{x:400,y:80}});
    await page.keyboard.press('Control+e');
    const palette = page.getByRole('dialog', {name:'Agents', exact:true});
    const search = palette.getByRole('combobox', {name:'Find agent'});
    await search.fill('Launcher');
    await check('launcher selects first match, arrows cycle and Enter opens selected agent', async () => {
      assert.equal(await palette.getByRole('option').count(),2);
      assert.match(await palette.getByRole('option', {selected:true}).innerText(), /Launcher Alpha/);
      await search.press('ArrowUp');
      assert.match(await palette.getByRole('option', {selected:true}).innerText(), /Launcher Beta/);
      await search.press('ArrowDown');
      assert.match(await palette.getByRole('option', {selected:true}).innerText(), /Launcher Alpha/);
      await search.press('ArrowDown');
      await page.screenshot({path:path.join(output,'launcher-desktop.png')});
      const rect = await palette.boundingBox(); assert.equal(Math.round(rect.width),580); assert(Math.abs(rect.y-118)<2);
      await search.press('Enter');
      await until(() => palette.count(), n=>n===0, 'launcher closed after Enter');
      assert.match(await page.locator('.ui-shell-agent-row[aria-current=\"page\"]').first().innerText(),/Launcher Beta/);
    });
    await page.locator('.ui-shell-main').click({position:{x:400,y:80}});
    await page.keyboard.press('Control+e');
    await check('launcher recent selection, empty results, Escape and narrow layout', async () => {
      assert((await palette.textContent()).includes('Recent agents'));
      await search.fill('Launcher Beta');
      await search.press('Enter');
      await until(()=>palette.count(),n=>n===0,'current agent Enter closes launcher');
      await page.locator('.ui-shell-main').click({position:{x:400,y:80}});
      await page.keyboard.press('Control+e');
      await search.fill('Launcher Beta');
      await palette.getByRole('option').click();
      await until(()=>palette.count(),n=>n===0,'current agent click closes launcher');
      await page.locator('.ui-shell-main').click({position:{x:400,y:80}});
      await page.keyboard.press('Control+e');

      await search.fill('no match exists');
      assert.equal(await palette.getByRole('option').count(),0);
      assert((await palette.innerText()).includes('No agents found'));
      await search.press('Enter'); assert(await palette.isVisible());
      await page.setViewportSize({width:390,height:844});
      await search.fill('Launcher');
      await page.screenshot({path:path.join(output,'launcher-narrow.png')});
      const rect=await palette.boundingBox(); assert(rect.x>=0 && rect.x+rect.width<=390);
      assert(Math.abs(rect.y-24)<2);
      await search.press('Escape'); await until(()=>palette.count(),n=>n===0,'Escape closes launcher');
    });
    await check('actual launcher activations keep unique MRU order capped at five',async()=>{
      await page.setViewportSize({width:1440,height:1000});
      for(let n=1;n<=6;n++) {
        const title='Recent '+n;
        await api('POST','agents',{title});
        await page.locator('.ui-shell-agent-row').filter({hasText:title}).waitFor();
        await page.locator('.ui-shell-main').click({position:{x:400,y:80}});
        await page.keyboard.press('Control+e');await palette.waitFor();
        await search.fill(title);await search.press('Enter');
        await until(()=>palette.count(),n=>n===0,'MRU activation closes');
      }
      const recentNames=()=>palette.locator('.ui-shell-launcher-results').evaluate(list=>{
        const names=[];let recent=false;
        for(const node of list.children) {
          if(node.classList.contains('ui-shell-launcher-group')) recent=node.textContent==='Recent agents';
          else if(recent&&node.classList.contains('ui-shell-launcher-result'))
            names.push(node.querySelector('.ui-shell-launcher-name').textContent);
        }
        return names;
      });
      const reopen=async()=>{
        await page.getByRole('button',{name:'Find agent',exact:true}).focus();
        await page.keyboard.press('Control+e');await palette.waitFor();await search.fill('');
      };
      await reopen();assert.deepEqual(await recentNames(),['Recent 6','Recent 5','Recent 4','Recent 3','Recent 2']);
      await search.fill('Recent 6');await search.press('Enter');
      await until(()=>palette.count(),n=>n===0,'same current MRU Enter closes');
      await reopen();assert.deepEqual(await recentNames(),['Recent 6','Recent 5','Recent 4','Recent 3','Recent 2']);
      await search.fill('Recent 6');await palette.getByRole('option').click();
      await until(()=>palette.count(),n=>n===0,'same current MRU click closes');
      await reopen();assert.deepEqual(await recentNames(),['Recent 6','Recent 5','Recent 4','Recent 3','Recent 2']);
      await search.press('Escape');
    });
    await check('global launcher shortcut ignores composing keys and works after composition',async()=>{
      const opener=page.getByRole('button',{name:'Find agent',exact:true});
      await opener.focus();
      await opener.evaluate(node=>node.dispatchEvent(new KeyboardEvent('keydown',{
        key:'e',ctrlKey:true,isComposing:true,bubbles:true})));
      await sleep(50);assert.equal(await palette.count(),0);
      await page.keyboard.press('Control+e');await palette.waitFor();
      await search.press('Escape');await until(()=>palette.count(),n=>n===0,'post-composition launcher closes');
      await until(()=>opener.evaluate(node=>node===document.activeElement),Boolean,'opener focus returns');
    });
    await check('stationary pointer never steals long-list keyboard selection during scroll',async()=>{
      for(let n=1;n<=20;n++) await api('POST','agents',{title:'Review '+String(n).padStart(2,'0')});
      await page.locator('.ui-shell-agent-row').filter({hasText:'Review 20'}).waitFor();
      const opener=page.getByRole('button',{name:'Find agent',exact:true});
      await opener.focus();await page.keyboard.press('Control+e');await palette.waitFor();
      await search.fill('Review');
      await until(()=>palette.getByRole('option').count(),n=>n===20,'scoped Review matches');
      const first=palette.getByRole('option').first();await first.hover();await search.focus();
      await search.press('ArrowUp');await sleep(150);
      assert.match(await palette.getByRole('option',{selected:true}).textContent(),/Review 20/);
      assert(await palette.locator('.ui-shell-launcher-results').evaluate(node=>node.scrollTop>0));
      await search.press('Enter');await until(()=>palette.count(),n=>n===0,'long-list Enter closes');
      assert.match(await page.locator('.ui-shell-agent-row[aria-current=\"page\"]').first().innerText(),/Review 20/);
      await opener.focus();await page.keyboard.press('Control+e');await palette.waitFor();
      await search.fill('Review');await palette.getByRole('option').first().hover();await search.focus();
      await search.press('ArrowUp');await sleep(150);
      assert.match(await palette.getByRole('option',{selected:true}).textContent(),/Review 20/);
      await search.press('ArrowDown');await sleep(150);
      assert.match(await palette.getByRole('option',{selected:true}).textContent(),/Review 01/);
      for(let n=0;n<10;n++) await search.press('ArrowDown');await sleep(150);
      assert.match(await palette.getByRole('option',{selected:true}).textContent(),/Review 11/);
      const pointerChoice=palette.getByRole('option').filter({hasText:'Review 12'});
      await pointerChoice.hover();await sleep(50);
      assert.match(await palette.getByRole('option',{selected:true}).textContent(),/Review 12/);
      await pointerChoice.click();await until(()=>palette.count(),n=>n===0,'real pointer click closes');
      assert.match(await page.locator('.ui-shell-agent-row[aria-current=\"page\"]').first().innerText(),/Review 12/);
    });
    await require('./ui-production-dogfood-runtime.cjs').runConversationDogfood({page,api,check,until,agent,awaitProcessed,output,uploads});
    await require('./ui-production-restoration-runtime.cjs').runRestoration({page,context,api,check,until,agent,rows,awaitProcessed,output});
    await require('./ui-production-scroll-loadout-runtime.cjs').runScrollLoadout({page,context,api,check,until,output,awaitProcessed});
    await require('./ui-production-selection-focus-runtime.cjs').runSelectionFocus({page,api,check,until,agent,output});
    await require('./ui-production-next16-conversation-runtime.cjs').runNext16Conversation({page,context,api,check,until,agent,output,awaitProcessed,phase:progress.mark});
    });
    await runSection(profile, 'management', async () => {
    const management = require('./ui-production-next16-management-runtime.cjs');
    const skillFixture = {name:'ui-next16-generated'};
    const originalSkill = await api('GET', `skills/${skillFixture.name}`);
    const originalManagementRoute = page.url();
    const providerRequestLog = process.env.UI_RUNTIME_PROVIDER_REQUEST_LOG;
    const providerContainer = process.env.UI_RUNTIME_PROVIDER_CONTAINER;
    if (providerContainer) assert.match(providerContainer, /^saturn-ui-regression-[a-f0-9]{12}$/,
      'only the disposable runner container may supply synthetic request receipts');
    const providerRequests = providerRequestLog ? () => providerContainer
      ? execFileSync('docker', ['exec',providerContainer,'cat',providerRequestLog],
        {encoding:'utf8',maxBuffer:64*1024*1024})
      : fs.readFileSync(providerRequestLog,'utf8') : undefined;
    let managementResult;
    try {
      managementResult = await management.runNext16Management({page,context,api,check,until,agent,output,awaitProcessed,
        skillFixture,providerRequests});
    } catch (error) {
      managementResult = {created:Array.isArray(error?.created) ? error.created : []};
      throw error;
    } finally {
      await check('next16 management restores owned fixtures and the host route', async () => {
        const cleanupErrors = [];
        const attempt = async (label, action) => {
          try { await action(); } catch (error) { cleanupErrors.push(`${label}: ${error.message}`); }
        };
        const created = managementResult?.created || [];
        await attempt('owned agent cleanup', () => management.cleanupNext16Management({page,context},created));
        for (const id of created) await attempt(`terminated ${id}`, async () => {
          assert.equal((await api('GET',`agents/${id}`)).status,'terminated');
        });
        await attempt('restore namespaced skill body', async () => {
          await api('PUT',`skills/${skillFixture.name}`,{body:originalSkill.body});
          const restored = await api('GET',`skills/${skillFixture.name}`);
          assert.equal(restored.body,originalSkill.body);
          assert.equal(restored.created_by_agent_id,originalSkill.created_by_agent_id);
        });
        await attempt('restore host route', async () => {
          await page.goto(originalManagementRoute);
          await page.locator('[data-production-ui="opt-in"]').waitFor();
        });
        assert.deepEqual(cleanupErrors,[],'next16 management cleanup must not silently leak state');
      });
    }
    });
    await runSection(profile, 'full', async () => {
    await require('./ui-production-message-dates-runtime.cjs').runMessageDates({page,context,api,check,until,agent,output,awaitProcessed});
    await require('./ui-production-ask-navigation-runtime.cjs').runAskNavigation({page,api,check,until,agent,output,awaitProcessed});
    await require('./ui-production-composer-placeholder-runtime.cjs').runComposerPlaceholder({page,context,check,until,output});
    const spacing=require('./ui-production-composer-spacing-runtime.cjs');
    await spacing.runComposerSpacing({page,api,check,until,agent,output,awaitProcessed});
    await require('./ui-production-narrow-chat-runtime.cjs').runNarrowChatLayout({page,api,check,until,agent,output,awaitProcessed});
    await require('./ui-production-question-shortcut-runtime.cjs').runQuestionShortcut({page,api,check,until,agent,output,awaitProcessed});
    const queuedLayout=[];
    await require('./ui-production-own-queue-runtime.cjs').runOwnQueue({page,context,api,check,until,agent,output,awaitProcessed,
      assertLayout:async label=>{await spacing.assertComposerSpacing(page,label,queuedLayout);fs.writeFileSync(path.join(output,'composer-spacing-queue.json'),JSON.stringify(queuedLayout,null,2));}});
    await require('./ui-production-daily-shell-runtime.cjs').runDailyShell({page,context,api,check,until,agent,output,awaitProcessed});
    await require('./ui-production-daily-conversation-runtime.cjs').runDailyConversation({page,context,api,check,until,agent,output,awaitProcessed});
    });
    await runSection(profile, 'configuration', async () => {
    await check('C1 configuration suite completes independently', async () => {
      const configurationContext = await browser.newContext({
        storageState:await context.storageState(), viewport:{width:1440,height:1000},
        recordVideo:{dir:output,size:{width:1440,height:1000}},
      });
      await configurationContext.addInitScript(() => {
        if (location.protocol === 'http:' || location.protocol === 'https:') {
          localStorage.setItem('saturn_viz_tutorial_v2',JSON.stringify({completed:true}));
        }
      });
      const configurationPage = await configurationContext.newPage();
      const configurationApi = async (method, endpoint, data) => {
        const response = await configurationContext.request.fetch(new URL('/api/v1/'+endpoint,base).href,
          {method,data,headers:{Origin:base.origin}});
        assert(response.ok(),`${method} ${endpoint}: ${response.status()} ${await response.text()}`);
        return response.status()===204 ? null : response.json();
      };
      try {
        await configurationPage.goto(url.href);
        await configurationPage.locator('[data-production-ui="opt-in"]').waitFor();
        await require('./ui-production-configuration-runtime.cjs')
          .runConfiguration({page:configurationPage, api:configurationApi, check, until, output});
      } finally { await configurationContext.close(); }
    });
    });
    await runSection(profile, 'full', async () => {
    await check('C2 provider and connections real-runtime suite', async () => {
      // A clean page avoids retained Settings drafts from an earlier failed assertion.
      const providerPage = await context.newPage();
      try {
        await providerPage.goto(url.href); await providerPage.locator('[data-production-ui="opt-in"]').waitFor();
        suiteReports.push(await require('./ui-production-providers-runtime.cjs')
          .runProvidersRuntime({page:providerPage, baseURL:base.href, isolated:true}));
      } finally { await providerPage.close(); }
    });
    // These are explicitly response fixtures, not backend or remote consent proof.
    for (const [suite, run] of [
      ['C2 GitHub and private-host response projections', require('./ui-production-connections-fixtures.cjs').runConnectionsFixtures],
      ['C2 discovery and Codex response projections', require('./ui-production-providers-runtime.cjs').runProvidersFixtures],
    ]) await check(suite + ' (response-fixture-only)', async () => {
      const fixturePage = await context.newPage();
      try {
        await fixturePage.goto(url.href); await fixturePage.locator('[data-production-ui="opt-in"]').waitFor();
        suiteReports.push(await run({page:fixturePage,isolated:true}));
      } finally { await fixturePage.close(); }
    });
    });
    await runSection(profile, 'full', async () => {
      await check('legacy settings suite completes with restored owned state', async () => {
        await require('./ui-legacy-settings-runtime.cjs').runLegacySettings({context,api,check,until,baseURL:base.href});
      });
      await check('legacy composer suite completes with owned cleanup', async () => {
        await require('./ui-legacy-composer-runtime.cjs').runLegacyComposer({context,api,check,until,baseURL:base.href,awaitProcessed});
      });
    });
    await check('no uncaught browser error', async () => {
      globalErrorBoundaryCount = errors.length;
      assert.deepEqual(errors, []);
    });
    await page.screenshot({path: path.join(output, 'completed-chat.png')});
  } catch (error) {
    failures.push({name: 'runtime/browser setup or lifecycle', error: error.stack});
  } finally {
    const finish = async (phase, action) => {
      const mark = state => {
        try { progress.mark(phase, state); }
        catch (error) { failures.push({name:phase+' progress',error:error.message}); }
      };
      mark('start');
      try { await action(); }
      catch (error) { failures.push({name:phase,error:error.message}); }
      finally { mark('end'); }
    };
    await finish('browser-final-cleanup', async () => {
      await finish('final-browser-evidence', async () => {
        const observed = await page.evaluate(() => window.lifecycle).catch(() => null);
        const visible = await page.locator('body').innerText().catch(() => 'Page unavailable');
        await page.screenshot({path: path.join(output, 'final-browser.png')}).catch(() => {});
        fs.writeFileSync(path.join(output, 'browser.json'), JSON.stringify({...runIdentity, agent: agent &&
          {id: agent.id, title: agent.title}, requests, history, observed, errors, errorDiagnostics, global_error_boundary_count:globalErrorBoundaryCount, failures,
          traces, uploads, files, suiteReports, checks, visible: visible.slice(0, 12000)}, null, 2));
      });
      await finish('final-dogfood-trace', saveDogfoodTrace);
      await finish('final-context-close', () => context.close());
      await finish('final-browser-close', () => browser.close());
    });
  }
  recordResults(true);
  validateResults(manifest, {...runIdentity,complete:true,checks,failures,errors});
  assert.deepEqual(failures, [], 'actual runtime lifecycle regressions');
  console.log(`PASS actual runtime ${profile} profile: ${checks.length} executed; ${manifest.not_selected.length} not selected`);
})().catch(error => {console.error(error); process.exitCode = 1;});
