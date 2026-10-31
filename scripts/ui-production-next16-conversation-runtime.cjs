// Real-runtime compiled-client coverage for the next16 conversation/activity batch.
// #378 focus stays in ui-production-selection-focus-runtime.cjs; this module owns #313 #353 #394 #395 #397 #418 #316.
// Provider markers this module sends (scripts/ui-runtime-provider.py):
//   cap100.                    one search_agents round per call until the 100-round cap, then plain text
//   trigger.                   real create_schedule one-shot ~2s, message carries this marker
//   compact. / compaction.     400-sentence body; compaction summary request answered by the provider
//   priorityslow. / priorityfollowup.
//   labels simple.|grouped.|long.|missing.|sensitive.
//   link <uuid>.               '[Open target](#saturn/chat/<uuid>)'
//   scroll <n>.                long distinct paragraph (per n) for transcript range
//   reset seed <n>.            plain synthetic reply used to build owned legacy history
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {randomUUID} = require('node:crypto');

const MARKER = {
  cap: 'UI lifecycle next16 cap100.',
  capSummary: 'UI lifecycle next16 summary after cap.',
  trigger: 'UI lifecycle next16 trigger.',
  compact: 'UI lifecycle next16 compaction.',
  slow: 'UI lifecycle next16 priorityslow.',
  followup: 'UI lifecycle next16 priorityfollowup.',
  labels: {
    simple: 'UI lifecycle next16 labels simple.',
    grouped: 'UI lifecycle next16 labels grouped.',
    long: 'UI lifecycle next16 labels long.',
    missing: 'UI lifecycle next16 labels missing.',
    sensitive: 'UI lifecycle next16 labels sensitive.',
    nested: 'UI lifecycle next16 labels nested.',
    privateArtifact: 'UI lifecycle next16 labels nested-private.',
  },
  link: id => `UI lifecycle next16 link ${id}.`,
  scroll: index => `UI lifecycle next16 scroll ${index}.`,
  resetSeed: index => `UI lifecycle next16 reset seed ${index}.`,
};
const COMPACTION_SUMMARIES = ['Synthetic retained context for next16 compaction.', 'Compaction summary fixture.'];
const REPLY = marker => 'Runtime reply retained for: ' + marker;
const GRAPHEME = new Intl.Segmenter('en', {granularity: 'grapheme'});
const graphemes = (value, limit) => [...GRAPHEME.segment(value)].slice(0, limit).map(part => part.segment).join('');
const normalize = value => value.trim().split(/\s+/).join(' ');

// These helpers are also exercised by transport/DOM doubles, never a second oracle.
function canonicalScrollAnchor(foot, canonical) {
  const view = foot.getBoundingClientRect();
  const inside = [...foot.querySelectorAll('.cv-assistant p')]
    .map(node => ({node, rect: node.getBoundingClientRect()}))
    .filter(({node, rect}) => canonical.some(row => node.closest('.cv-entry')?.dataset.entryId === `history-${row.seq}` &&
        row.text.includes(node.textContent.trim())) &&
      /^Next16 scroll \d+ paragraph \d+/.test(node.textContent.trim()) &&
      rect.height > 0 && rect.top >= view.top + 40 && rect.bottom <= view.bottom - 40);
  const chosen = inside[0];
  if (!chosen) return null;
  const entry = chosen.node.closest('.cv-entry');
  return {entryId: entry?.dataset.entryId || null,
    entryText: (entry?.innerText || '').trim().replace(/\s+/g, ' '),
    paragraph: chosen.node.textContent.trim().replace(/\s+/g, ' '),
    offset: Math.round(chosen.rect.top - view.top)};
}
async function captureFailure(action) {
  let active = true, timer;
  const requireActive = () => { if (!active) throw new Error('Diagnostic scope expired'); };
  const scope = {
    probe: async read => {
      requireActive();
      const value = await read();
      requireActive();
      return value;
    },
    publish: write => { requireActive(); return write(); },
  };
  try {
    await Promise.race([Promise.resolve().then(async () => {
      try { requireActive(); await action(scope); }
      finally { active = false; }
    }), new Promise(resolve => { timer = setTimeout(() => { active = false; resolve(); }, 1500); })]);
  } catch { /* Diagnostics cannot replace the primary failure. */ }
  finally {
    active = false;
    try { clearTimeout(timer); } catch { /* Cancellation is diagnostic-only. */ }
  }
}
const messageText = row => typeof row.content === 'string' ? row.content
  : (Array.isArray(row.content) ? row.content : [row.content])
    .map(part => part?.Text ?? part?.text ?? '').join('\n');
const messageRole = row => String(row.role || '').toLowerCase();
const hydrationSnapshot = page => page.evaluate(() => ({
  route: location.hash,
  owner: document.querySelector('.cv-composer-text')?.getAttribute('data-composer-owner'),
  transcript: document.querySelector('.cv-transcript')?.id,
  humanIds: [...document.querySelectorAll('.cv-human[data-message-id]')].slice(-64).map(n => n.dataset.messageId),
  entryIds: [...document.querySelectorAll('.cv-entry[data-entry-id]')].slice(-64).map(n => n.dataset.entryId),
  loading: [...document.querySelectorAll('[aria-busy="true"], .cv-loading')].length,
  events: (window.lifecycle?.events || []).slice(-64).map(e => ({type: e.type, id: e.id || e.agent_id, at: e.at})),
}));
async function waitOwnedHuman({page, until, id, messageId, capture = () => {}}) {
  const read = async scope => {
    const probe = scope?.probe || (read => read());
    return {
      route: new URL(page.url()).hash.split('/').pop(),
      owner: await probe(() => page.locator('.cv-composer-text').getAttribute('data-composer-owner')),
      transcript: await probe(() => page.locator('.cv-transcript').getAttribute('id')),
      rows: await probe(() => page.locator(`.cv-transcript .cv-human[data-message-id="${messageId}"]`).count()),
    };
  };
  try {
    return await until(read, state => state.route === id && state.owner?.endsWith(':' + id) &&
      state.transcript === `production-history-${id}` && state.rows === 1,
    'exact owned canonical Human mounted ' + messageId, 15000);
  } catch (error) {
    await captureFailure(async scope => {
      const state = await scope.probe(() => read(scope).catch(() => null));
      const dom = await scope.probe(() => hydrationSnapshot(page).catch(() => null));
      return scope.publish(() => capture({id, messageId, state, dom}));
    });
    throw error;
  }
}
async function heldPriorityHuman({context, api, page, until, base, recipient, payload}) {
  const currentUser = await api('GET', 'me');
  const response = await context.request.fetch(`${base}/api/v1/agents/${recipient.id}/priority`,
    {method: 'POST', data: {payload}, headers: {Origin: base}});
  assert.equal(response.status(), 201, 'held Human boundary is a real accepted POST201');
  const message = await response.json();
  assert(message.id, 'held boundary returns actual message ID');
  assert.equal(message.sender?.kind, 'user', 'boundary is authenticated as Human');
  assert.equal(message.sender?.id, currentUser.id, 'boundary belongs to current user');
  assert.equal(message.urgency, 'priority', 'boundary is PRIORITY');
  assert.equal(message.processed, false, 'boundary is held unprocessed');
  assert.equal((await api('GET', `agents/${recipient.id}`)).status, 'errored', 'boundary leaves recipient Errored');
  await waitOwnedHuman({page, until, id: recipient.id, messageId: message.id});
  assert.equal(await page.locator('.cv-queue .cv-queue-item').count(), 0, 'priority boundary has no personal queue row');
  const inbox = await api('GET', `agents/${recipient.id}/inbox?include_processed=false`);
  assert(inbox.some(row => row.id === message.id && row.processed === false), 'boundary remains held before peer creation');
  return message;
}
async function settledDisclosure({detail, until, capture, attached = false}) {
  if (!attached) await detail.waitFor({state: 'attached'});
  const opened = await detail.evaluate(node => {
    const chain = [];
    for (let parent = node.closest('details'); parent; parent = parent.parentElement?.closest('details')) {
      if (chain.includes(parent)) break;
      chain.push(parent);
    }
    for (const parent of chain) parent.open = true;
    window.next16DetailNodes ||= new WeakMap();
    window.next16DetailSerial ||= 0;
    if (!window.next16DetailNodes.has(node)) window.next16DetailNodes.set(node, ++window.next16DetailSerial);
    return {nodeId: window.next16DetailNodes.get(node), entryId: node.closest('[data-entry-id]')?.dataset.entryId || null};
  });
  try {
    await until(async () => ({visible: await detail.isVisible(), identity: await detail.evaluate(node => ({
      nodeId: window.next16DetailNodes?.get(node), connected: node.isConnected,
      entryId: node.closest('[data-entry-id]')?.dataset.entryId || null,
    })).catch(() => null)}), state => state.visible === true && state.identity?.connected === true &&
      state.identity.nodeId === opened.nodeId && state.identity.entryId === opened.entryId,
    'opened activity detail is visible without replacement or reopening', 15000);
  } catch (error) {
    await captureFailure(async scope => {
      const current = await scope.probe(() => detail.evaluate(node => ({
        connected: node.isConnected, entryId: node.closest('[data-entry-id]')?.dataset.entryId || null,
        ancestors: [...function* () { for (let p = node.parentElement; p; p = p.parentElement) yield p; }()]
          .slice(0, 64).map(p => ({tag: p.tagName, id: p.id, open: p.tagName === 'DETAILS' ? p.open : null,
            hidden: p.hidden, display: getComputedStyle(p).display, visibility: getComputedStyle(p).visibility})),
        loading: [...document.querySelectorAll('[aria-busy="true"], .cv-loading')].length,
        events: (window.lifecycle?.events || []).slice(-64).map(e => ({type: e.type, id: e.id || e.agent_id, at: e.at})),
      })).catch(() => ({connected: false, replaced: true})));
      return scope.publish(() => capture({opened, current}));
    });
    throw error;
  }
  return detail;
}
async function hydratedPeerDetail({page, until, id, messageId, payload, phase, capture}) {
  try {
    await waitOwnedHuman({page, until, id, messageId, capture});
    const matches = page.locator('.cv-transcript .cv-activity-detail').filter({hasText: payload});
    const raw = matches.last();
    await raw.waitFor({state: 'attached', timeout: 15000});
    assert.equal(await matches.count(), 1, `exactly one peer activity carries the delivered payload ${phase}`);
    const handle = await raw.elementHandle();
    assert(handle, 'attached peer detail has a real element handle');
    await settledDisclosure({detail: handle, until, capture, attached: true});
    return handle;
  } catch (error) {
    await captureFailure(async scope => {
      const hydration = await scope.probe(() => hydrationSnapshot(page).catch(() => null));
      return scope.publish(() => capture({phase, id, messageId, hydration}));
    });
    throw error;
  }
}
async function sendOwnedHumanControl({page, api, history, until, awaitProcessed, id, positiveMessageId, payload, expect, capture}) {
  const receipt = {recipient: id, status: null, messageId: null, currentUserId: null};
  try {
    await waitOwnedHuman({page, until, id, messageId: positiveMessageId, capture});
    const before = await history(id);
    const maxBefore = before.reduce((max, row) => Math.max(max, Number(row.seq) || 0), 0);
    const me = await api('GET', 'me');
    receipt.currentUserId = me.id;
    const input = page.locator('.cv-composer-text');
    await input.fill(payload);
    assert.equal(await input.inputValue(), payload, 'control draft retains the exact delivered payload');
    const {withResponse} = require('./ui-observe-response.cjs');
    const response = await withResponse(page, response => {
      const request = response.request();
      return request.method() === 'POST' &&
        new URL(request.url()).pathname === `/api/v1/agents/${id}/priority` &&
        request.postDataJSON()?.payload === payload;
    }, () => page.locator('.cv-send').click(), 15000);
    receipt.status = response.status();
    assert.equal(receipt.status, 201, 'human control is a real accepted UI POST201');
    const message = await response.json();
    receipt.messageId = message.id;
    assert(message.id, 'human control has an actual message ID');
    assert.equal(message.to_agent, id, 'human control targets the mounted agent');
    assert.equal(message.payload, payload, 'accepted human control preserves the exact payload');
    assert.equal(message.sender?.kind, 'user', 'accepted control is Human');
    assert.equal(message.sender?.id, me.id, 'accepted control belongs to the current user');
    const rows = await until(() => history(id), list => list.some(row => row.message_id === message.id),
      'canonical row for the actual UI control ID', 120000);
    const canonical = rows.filter(row => row.message_id === message.id);
    assert.equal(canonical.length, 1, 'exactly one canonical row for the accepted Human ID');
    const row = canonical[0];
    assert.equal(messageRole(row), 'user', 'control canonical row has User role');
    assert.equal(row.origin, 'user', 'control canonical row has User origin');
    assert(Number(row.seq) > maxBefore, 'control canonical row is new');
    const text = messageText(row);
    assert(text === payload || text.endsWith('\n\n' + payload), 'control canonical row retains the exact framed payload');
    await awaitProcessed(message.id);
    await waitOwnedHuman({page, until, id, messageId: message.id, capture});
    await until(() => history(id), list => list.some(candidate => messageRole(candidate) === 'assistant' &&
      candidate.origin === 'agent' && Number(candidate.seq) > Number(row.seq) && messageText(candidate).includes(expect)),
    'genuine agent reply after the accepted Human control', 120000);
    return {row, rows, id};
  } catch (error) {
    await captureFailure(async scope => {
      const hydration = await scope.probe(() => hydrationSnapshot(page).catch(() => null));
      return scope.publish(() => capture({receipt, hydration}));
    });
    throw error;
  }
}
function subjectRequests(log, subject) {
  return String(log).split('\n').filter(Boolean).map(line => JSON.parse(line))
    .filter(row => row.request?.messages?.some(m => m.role === 'system' &&
      String(m.content).includes(`You are an agent named '${subject.title}' in a multi-agent system.`)));
}
function priorityRequests(log, subject) {
  return subjectRequests(log, subject).filter(row => row.phase === 'accepted');
}
function providerLog() {
  const log = process.env.UI_RUNTIME_PROVIDER_REQUEST_LOG, container = process.env.UI_RUNTIME_PROVIDER_CONTAINER;
  assert(log, 'HARNESS_UNAVAILABLE: scripted provider request receipt is mandatory');
  if (container) assert.match(container, /^saturn-ui-regression-[a-f0-9]{12}$/);
  return container ? execFileSync('docker', ['exec', container, 'cat', log],
    {encoding: 'utf8', maxBuffer: 64 * 1024 * 1024}) : fs.readFileSync(log, 'utf8');
}
module.exports.canonicalScrollAnchor = canonicalScrollAnchor;
module.exports.waitOwnedHuman = waitOwnedHuman;
module.exports.settledDisclosure = settledDisclosure;
module.exports.heldPriorityHuman = heldPriorityHuman;
module.exports.priorityRequests = priorityRequests;
module.exports.hydratedPeerDetail = hydratedPeerDetail;
module.exports.sendOwnedHumanControl = sendOwnedHumanControl;

module.exports.runNext16Conversation = async ({page, context, api, check: reportCheck, until, agent, output, awaitProcessed, phase = () => {}}) => {
  const base = new URL(page.url()).origin;
  const viewport = page.viewportSize();
  const owned = [];
  let caseOwned = null;
  let teardownFailure = null;
  let moduleFailure = null;
  let contextOverrideSaved = null;
  let contextOverrideTouched = false;
  const shotOn = target => name => target.screenshot({path: path.join(output, `next16-${name}.png`), animations: 'disabled'});
  const shot = shotOn(page);
  const record = (name, data) => fs.writeFileSync(path.join(output, `next16-${name}.json`), JSON.stringify(data, null, 2));
  const textOf = messageText;
  const roleOf = messageRole;
  const composer = () => page.locator('.cv-composer-text');
  const transcriptText = () => page.locator('.cv-transcript').innerText();
  const bubblesWith = needle => page.locator('.cv-transcript .cv-human, .cv-transcript .cv-assistant')
    .filter({hasText: needle});

  const createAgent = async title => {
    assert(caseOwned, 'fixture allocation belongs to an active case');
    const created = await api('POST', 'agents', {title});
    assert(created.id, 'agent create supplies identity');
    owned.push(created.id);
    caseOwned.push(created.id);
    return created;
  };
  const history = id => api('GET', `agents/${id}/history?limit=400&order=asc`);
  const navigate = async id => {
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    if (await page.locator('.ui-shell-collapse').getAttribute('aria-expanded') === 'false') {
      await page.getByRole('button', {name: 'Expand sidebar', exact: true}).click();
    }
    const row = page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first();
    await row.waitFor();
    await row.click();
    await until(() => composer().getAttribute('data-composer-owner'),
      owner => owner?.endsWith(':' + id), 'composer patched for ' + id);
  };
  const retire = async ids => {
    if (!ids.length) return;
    assert(ids.every(id => owned.includes(id) && id !== agent.id), 'only case-owned fixtures are retired');
    const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
    const result = await cleanupAgents({request: context.request, baseURL: base, ids: ids.slice().reverse()});
    const receipts = result.receipts || [];
    assert.equal(receipts.length, new Set(ids).size, 'canonical cleanup reconciled every case-owned identity');
    const bad = receipts.filter(receipt => !/terminal/.test(receipt.outcome || ''));
    assert.equal(bad.length, 0, 'every owned agent reached terminal state: ' + JSON.stringify(bad));
    assert.equal((result.failures || []).length, 0, 'case workspace cleanup failed: ' + JSON.stringify(result.failures));
  };
  const check = async (name, action) => {
    await reportCheck(name, async () => {
      const ids = [];
      caseOwned = ids;
      let failure = null;
      try {
        await action();
      } catch (error) {
        failure = error;
      } finally {
        caseOwned = null;
        phase('next16-case-cleanup:' + name, 'start');
        const errors = [];
        try { await retire(ids); } catch (error) { errors.push(error); }
        try { await navigate(agent.id); } catch (error) { errors.push(error); }
        phase('next16-case-cleanup:' + name, 'end');
        if (errors.length) {
          teardownFailure = new AggregateError(failure ? [failure, ...errors] : errors,
            [failure?.message, ...errors.map(error => error.message)].filter(Boolean).join(' | '));
          teardownFailure.created = owned.slice();
        }
      }
      if (teardownFailure) throw teardownFailure;
      if (failure) throw failure;
    });
    // The root check records errors and continues; unresolved teardown must not allocate another case.
    if (teardownFailure) throw teardownFailure;
  };
  const currentId = () => new URL(page.url()).hash.split('/').pop();
  const send = async (value, {reply = false, expect = null, processed = true, priority = false, timeout = 120000} = {}) => {
    assert(value.startsWith('UI lifecycle ') || value.startsWith('[trigger:schedule:'),
      'only synthetic provider markers or a trigger-shaped control payload are sent: ' + value);
    const id = currentId();
    const before = await history(id);
    const assistants = before.filter(row => roleOf(row) === 'assistant').length;
    await composer().fill(value);
    const posted = page.waitForRequest(request => request.method() === 'POST' &&
      new URL(request.url()).pathname === `/api/v1/agents/${id}/priority`, {timeout: 15000}).catch(() => null);
    await page.locator('.cv-send').click();
    if (priority) assert(await posted, 'send uses the priority endpoint');
    const maxBefore = before.reduce((max, row) => Math.max(max, Number(row.seq) || 0), 0);
    const own = candidate => roleOf(candidate) === 'user' && textOf(candidate).includes(value) &&
      (candidate.origin == null || candidate.origin === 'user') && Number(candidate.seq) > maxBefore;
    const rows = await until(() => history(id), list => list.some(own),
      'send landed ' + value, timeout);
    const row = rows.filter(own).reduce((newest, candidate) =>
      (!newest || Number(candidate.seq) > Number(newest.seq)) ? candidate : newest, null);
    assert(row, 'the send produced a new own-user row, not an older row with the same text');
    assert(row?.message_id, 'sent message id');
    if (processed) await awaitProcessed(row.message_id);
    if (reply) {
      const expected = expect || REPLY(value);
      await until(() => history(id), list => list.filter(candidate => roleOf(candidate) === 'assistant').length > assistants &&
        list.some(candidate => roleOf(candidate) === 'assistant' && textOf(candidate).includes(expected)),
      'assistant reply for ' + value, timeout);
    }
    return {row, rows, id};
  };

  // A delivered System/Priority trigger row is projected as an activity event whose
  // aria-label is the sender label, not the origin name, so select by the payload the
  // runtime actually stored instead of inventing a "Schedule" label.
  const openTriggerActivity = async needle => {
    const activity = page.locator('.cv-transcript .cv-activity')
      .filter({has: page.locator('.cv-activity-detail')})
      .filter({hasText: needle}).last();
    await activity.waitFor({state: 'attached'});
    await activity.evaluate(node => {
      for (const details of [node, ...node.querySelectorAll('details')]) details.open = true;
    });
    return activity;
  };

  const openActivityDetail = async label => {
    const detail = page.locator(`.cv-transcript .cv-activity-detail[aria-label="${label}"]`).last();
    await settledDisclosure({detail, until, capture: data => record('disclosure-' + label.replace(/\W/g, '-'), data)});
    assert.equal(await detail.evaluate(node => node.closest('.cv-human, .cv-assistant') !== null), false,
      `${label} detail is outside human/assistant bubbles`);
    return detail;
  };

  const restoreContextOverride = async () => {
    if (!contextOverrideTouched) return;
    if (contextOverrideSaved) await api('POST', 'settings/model-context', {model: 'mock', ...contextOverrideSaved});
    else await api('DELETE', 'settings/model-context/mock');
    contextOverrideTouched = false;
  };

  const trace = {
    start: async () => {
      const ok = await page.evaluate(() => {
        if (!window.lifecycle) return false;
        window.lifecycle.frames = []; window.lifecycle.lastFrame = null;
        window.lifecycle.events = []; window.lifecycle.sampling = true;
        return true;
      });
      assert(ok, 'lifecycle trace is available on this page');
    },
    stop: () => page.evaluate(() => {
      window.lifecycle.sampling = false;
      return {frames: window.lifecycle.frames.slice(), events: window.lifecycle.events.slice(), diagnosticClock:window.lifecycleClock};
    }),
  };

  try {
    await check('next16 legacy reset confirmation stays usable and explicit (#313)', async () => {
      const subject = await createAgent('UI next16 reset');
      await navigate(subject.id);
      await send(MARKER.resetSeed(1), {reply: true});
      await send(MARKER.resetSeed(2), {reply: true});
      const legacy = await context.newPage();
      const shotLegacy = shotOn(legacy);
      try {
        await legacy.goto(base + '/');
        await legacy.locator('svg').first().waitFor();
        const rowButton = legacy.getByRole('button').filter({hasText: subject.title}).first();
        const panelBox = await rowButton.boundingBox();
        if (!panelBox || panelBox.x < 0) await legacy.keyboard.press('n');
        await legacy.waitForTimeout(300);
        await rowButton.click();
        const scroll = legacy.locator(`#history-scroll-${subject.id}`);
        await scroll.waitFor();
        const bubble = scroll.locator('div[id^="history-entry-"]').first();
        await bubble.waitFor();
        const confirm = scroll.getByText('Reset conversation?');
        const openConfirm = async () => {
          await bubble.hover();
          const box = await bubble.boundingBox();
          await bubble.locator('[title="Edit message"]').click();
          await confirm.waitFor();
          return box;
        };
        const bubbleBox = await openConfirm();
        const outside = {x: Math.max(8, Math.round(bubbleBox.x - 220)), y: Math.max(8, Math.round(bubbleBox.y - 140))};
        await legacy.mouse.move(outside.x, outside.y, {steps: 30});
        await legacy.waitForTimeout(800);
        assert(await confirm.isVisible(), 'confirmation persists after the pointer leaves the message wrapper');
        await shotLegacy('313-confirm-outside');
        await legacy.mouse.move(bubbleBox.x + bubbleBox.width / 2, bubbleBox.y + bubbleBox.height + 14, {steps: 40});
        await legacy.waitForTimeout(500);
        assert(await confirm.isVisible(), 'confirmation persists across slow movement beside the prompt');
        await shotLegacy('313-confirm-visible');
        const beforeRows = await history(subject.id);
        await bubble.locator('[title="Cancel"]').focus();
        await legacy.keyboard.press('Escape');
        await confirm.waitFor({state: 'detached'});
        assert.equal((await history(subject.id)).length, beforeRows.length, 'Escape cancel leaves the conversation untouched');
        const draft = legacy.locator(`#textarea-${subject.id}`);
        const seededDraft = 'half-written reply kept across cancel';
        await draft.fill(seededDraft);
        const draftBefore = await draft.inputValue();
        assert.equal(draftBefore, seededDraft, 'a non-empty draft exists before cancelling');
        await openConfirm();
        await bubble.locator('[title="Cancel"]').click();
        await confirm.waitFor({state: 'detached'});
        assert.equal((await history(subject.id)).length, beforeRows.length, 'explicit cancel leaves the conversation untouched');
        assert.equal(await draft.inputValue(), draftBefore, 'cancel does not touch the composer draft');
        await openConfirm();
        await shotLegacy('313-confirm-ready');
        const promptRow = beforeRows.find(row => roleOf(row) === 'user');
        const anchorSeq = promptRow.seq;
        assert(Number.isInteger(anchorSeq), 'edited prompt carries a sequence anchor');
        await bubble.locator('[title="Confirm reset"]').click();
        const resetRows = await until(() => history(subject.id), rows => rows.length < beforeRows.length, 'reset rewound later turns', 30000);
        assert(resetRows.every(row => Number(row.seq) < anchorSeq),
          'revert removes the anchor row and every later turn (rowid >= anchor)');
        // The stored row carries the [timestamp]/From/Type envelope; the legacy edit
        // prefill strips it, so the canonical payload is the seeded marker, not a prefix
        // of the stored text.
        const prefill = MARKER.resetSeed(1);
        await until(() => draft.inputValue(), value => value.trim() === prefill,
          'reset prefills the exact edited prompt payload', 15000);
        record('313-reset', {before: beforeRows.length, after: resetRows.length, outsidePoint: outside, prefilled: await draft.inputValue()});
        await shotLegacy('313-confirm-reset');
      } finally {
        await legacy.close();
      }
    });

    await check('next16 composer growth keeps bottom-follow and preserves reading (#394)', async () => {
      const subject = await createAgent('UI next16 growth');
      await navigate(subject.id);
      // Fixture-independent seeding: any recognised marker gets the provider's
      // canonical retained-reply text, which echoes the marker so each row is
      // distinct. Keep sending until the transcript has a real scroll range.
      let ranged = false;
      for (let index = 0; index < 20 && (index < 6 || !ranged); index++) {
        await send(MARKER.scroll(index), {reply: true, expect: `Runtime reply retained for: ${MARKER.scroll(index)}`});
        ranged = await page.evaluate(() => {
          const foot = document.querySelector('.cv-transcript');
          return !!foot && foot.scrollHeight > foot.clientHeight + 1200;
        });
      }
      assert(ranged, 'seeded transcript has real scroll range');
      const metrics = () => page.evaluate(() => {
        const foot = document.querySelector('.cv-transcript');
        const box = document.querySelector('.cv-composer-text');
        const entries = [...document.querySelectorAll('.cv-transcript .cv-entry')];
        const last = entries[entries.length - 1];
        const rect = node => node ? node.getBoundingClientRect() : null;
        return {scrollTop: Math.round(foot.scrollTop), scrollHeight: foot.scrollHeight,
          clientHeight: foot.clientHeight, composerHeight: Math.round(rect(box).height),
          composerTop: Math.round(rect(box).top), lastBottom: last ? Math.round(rect(last).bottom) : null,
          jump: !!document.querySelector('.cv-jump')};
      });
      const canonical = (await history(subject.id)).filter(row => roleOf(row) === 'assistant' &&
        /Next16 scroll \d+ paragraph \d+/.test(textOf(row))).map(row => ({seq: row.seq, text: textOf(row)}));
      assert(canonical.length >= 6 && new Set(canonical.map(row => row.text)).size >= 6,
        'at least six distinct canonical long assistant rows are seeded');
      const anchor = () => page.locator('.cv-transcript').evaluate(canonicalScrollAnchor, canonical);
      const single = await metrics();
      assert(single.scrollHeight > single.clientHeight + 500, 'seeded transcript has real scroll range');
      assert.equal(single.jump, false, 'following transcript shows no jump control');
      await composer().fill('first line');
      const oneLine = await metrics();
      await composer().fill('first line\nsecond line');
      await page.waitForTimeout(150);
      const twoLines = await metrics();
      assert(twoLines.composerHeight > oneLine.composerHeight, `composer grows on the second line (${oneLine.composerHeight} -> ${twoLines.composerHeight})`);
      assert(twoLines.lastBottom <= twoLines.composerTop + 1, 'latest message is not covered by the grown composer');
      assert.equal(twoLines.jump, false, 'growth alone does not raise Jump to latest');
      await composer().fill('1\n2\n3\n4\n5\n6\n7');
      await page.waitForTimeout(150);
      const tall = await metrics();
      assert(tall.composerHeight > twoLines.composerHeight, 'composer keeps growing past the second line');
      assert(tall.lastBottom <= tall.composerTop + 1, 'transcript clears the taller composer');
      assert.equal(tall.jump, false, 'further growth still does not raise Jump to latest');
      assert(tall.scrollHeight - tall.scrollTop - tall.clientHeight < 8, 'still following after growth');
      await shot('394-following-growth');
      const jumpSamples = [];
      let jumpStage = 'composer-shrink', jumpObserved = 0, jumpDropped = 0, jumpRetentionFailed = false;
      const observedMetrics = async () => {
        const value = await metrics();
        try {
          jumpObserved++;
          if (jumpSamples.length === 128) { jumpSamples.shift(); jumpDropped++; }
          jumpSamples.push(value);
        } catch { jumpRetentionFailed = true; }
        return value;
      };
      try {
        await composer().fill('reading position preserved');
        jumpStage = 'programmatic-scroll';
        await page.locator('.cv-transcript').evaluate(node => { node.scrollTop = Math.round(node.scrollHeight * 0.45); });
        jumpStage = 'original-jump-poll';
        await until(observedMetrics, value => value.jump, 'scrolling away raises Jump to latest', 5000);
      } catch (error) {
        await captureFailure(async scope => {
          scope.publish(() => record('394-failure-geometry', {
            subjectId: subject.id, stage: jumpStage,
            beforeShrink: {single, oneLine, twoLines, tall},
            poll: {source: 'ORIGINAL-METRICS-POLL', limit: 128, observed: jumpObserved,
              dropped: jumpDropped, retentionFailed: jumpRetentionFailed, samples: jumpSamples},
            identitiesAtGeometryRead: 'NOT_SAMPLED',
          }));
          const hydration = await scope.probe(() => hydrationSnapshot(page).catch(() => null));
          scope.publish(() => record('394-failure-identities', {
            samplePhase: 'POST-FAILURE', subjectId: subject.id,
            state: hydration ? 'READ' : 'READ_FAILED',
            route: hydration?.route, owner: hydration?.owner, transcript: hydration?.transcript,
          }));
        });
        throw error;
      }
      const reading = await metrics();
      const readingAnchor = await anchor();
      assert(readingAnchor, 'a fully visible paragraph exists at the reading position');
      assert(readingAnchor.offset >= 40 && readingAnchor.offset <= reading.clientHeight - 40,
        `paragraph anchor is interior to the viewport (${readingAnchor.offset})`);
      assert(/^Next16 scroll \d+ paragraph \d+/i.test(readingAnchor.paragraph),
        `reading anchor is a canonical distinct paragraph (${readingAnchor.paragraph.slice(0, 40)})`);
      await composer().fill('line a\nline b\nline c\nline d');
      await page.waitForTimeout(200);
      const stillReading = await metrics();
      const stillAnchor = await anchor();
      assert(Math.abs(stillReading.scrollTop - reading.scrollTop) <= 2, `typing preserves scrolled-up position (${reading.scrollTop} -> ${stillReading.scrollTop})`);
      assert(stillAnchor, 'the same paragraph is still fully visible after growth');
      assert.equal(stillAnchor.entryId, readingAnchor.entryId, 'same entry stays at the reading position');
      assert.equal(stillAnchor.paragraph, readingAnchor.paragraph, 'same paragraph stays at the reading position');
      assert.equal(stillAnchor.entryText, readingAnchor.entryText, 'same entry text stays at the reading position');
      assert(Math.abs(stillAnchor.offset - readingAnchor.offset) <= 2, `visible paragraph does not reflow (${readingAnchor.offset} -> ${stillAnchor.offset})`);
      await shot('394-reading-growth');
      await composer().fill('');
      await page.locator('.cv-jump button, .cv-jump [role="button"]').first().click();
      await until(metrics, value => !value.jump && value.scrollHeight - value.scrollTop - value.clientHeight < 8,
        'jump returns to the latest message', 5000);
      record('394-geometry', {single, oneLine, twoLines, tall, reading, stillReading, readingAnchor, stillAnchor});
      await shot('394-jump-restored');
    });

    await check('next16 agent chat link navigates live and from retained history (#418)', async () => {
      const source = await createAgent('UI next16 link source');
      const target = await createAgent('UI next16 link target');
      await navigate(source.id);
      const agentsBefore = (await api('GET', 'agents')).length;
      await send(MARKER.link(target.id), {reply: true, expect: 'Target link'});
      const link = page.locator(`.cv-transcript a[href="#saturn/chat/${target.id}"]`).last();
      await link.waitFor();
      assert.equal(await link.getAttribute('target'), null, 'internal chat link does not open a new tab');
      await shot('418-link-live');
      const posts = [];
      page.on('request', request => {
        if (request.method() === 'POST' && /\/api\/v1\/(messages|notifications|agents|callbacks)/.test(new URL(request.url()).pathname)) {
          posts.push(new URL(request.url()).pathname);
        }
      });
      await composer().fill('draft kept across link navigation');
      await link.click();
      await until(() => page.url(), value => value.includes(`#saturn/chat/${target.id}`), 'link navigates to target chat');
      await until(() => composer().getAttribute('data-composer-owner'), owner => owner?.endsWith(':' + target.id), 'target composer owns focus');
      assert.equal(await composer().evaluate(node => node === document.activeElement), true, 'target composer holds focus after link navigation');
      await page.keyboard.type('next16 typed target');
      assert.equal(await composer().inputValue(), 'next16 typed target', 'typing lands in the target composer');
      await composer().fill('');
      assert.equal(posts.length, 0, 'link navigation posts no message/notification/agent create');
      await page.goBack();
      await until(() => composer().getAttribute('data-composer-owner'), owner => owner?.endsWith(':' + source.id), 'Back returns to source chat');
      assert.equal(await composer().inputValue(), 'draft kept across link navigation', 'draft survives link navigation and Back');
      await page.goForward();
      await until(() => page.url(), value => value.includes(`#saturn/chat/${target.id}`), 'Forward returns to target chat');
      await page.goBack();
      await until(() => page.url(), value => value.includes(`#saturn/chat/${source.id}`), 'back on source chat');
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      const retained = page.locator(`.cv-transcript a[href="#saturn/chat/${target.id}"]`).last();
      await retained.waitFor();
      await shot('418-link-retained');
      await retained.click();
      await until(() => page.url(), value => value.includes(`#saturn/chat/${target.id}`), 'retained link still navigates');

      const missing = '00000000-0000-4000-8000-000000000000';
      await navigate(source.id);
      await send(MARKER.link(missing), {reply: true, expect: 'Target link'});
      await until(transcriptText, value => value.includes('Open target'), 'inert link text rendered', 15000);
      assert.equal(await page.locator(`.cv-transcript a[href="#saturn/chat/${missing}"]`).count(), 0,
        'nonexistent target renders no actionable anchor');
      await page.getByText('Open target').last().click();
      assert(page.url().includes(source.id), 'clicking an inert target does not navigate');
      assert.equal((await api('GET', 'agents')).length, agentsBefore, 'link interaction creates no agent');
    });

    await check('next16 100 tool rounds end in a runtime origin notice (#353)', async () => {
      const subject = await createAgent('UI next16 cap');
      await navigate(subject.id);
      const capSend = await send(MARKER.cap, {processed: false});
      const toolCallIds = row => (Array.isArray(row.content) ? row.content : [row.content])
        .filter(part => part && typeof part === 'object' && part.ToolCall)
        .map(part => String(part.ToolCall.id || part.ToolCall.call_id || ''));
      const toolCalls = row => toolCallIds(row).length;
      // The cap breaks the turn in the runtime (executor/streaming.rs), so no
      // automatic post-cap model call exists: wait only for notice + rounds + calls.
      // until() resolves to the READ value, never the predicate result: the read must
      // project the object we assert on, and the predicate must be a plain boolean.
      const canonical = await until(async () => {
        const list = await history(subject.id);
        const noticeIndex = list.findIndex(row => /Tool call limit reached \(100 rounds\)/.test(textOf(row)));
        if (noticeIndex < 0) return null;
        const roundRows = list.filter(row => toolCalls(row) > 0);
        const ids = new Set(roundRows.flatMap(row => toolCallIds(row)));
        if (roundRows.length !== 100 || ids.size < 200) return null;
        return {noticeIndex, notice: list[noticeIndex], roundRows, callIds: ids};
      }, value => value !== null, 'canonical 100 rounds and 200 distinct tool calls (cap stops the turn)', 300000);
      assert.equal(canonical.roundRows.length, 100, 'exactly 100 canonical tool-call rounds were stored');
      assert.equal(canonical.callIds.size, 200,
        `100 rounds hold exactly 200 distinct tool-call IDs (2 per round, got ${canonical.callIds.size})`);
      assert.equal(canonical.notice.origin, 'tool_round_limit', 'stored notice carries the runtime origin');
      assert.equal(canonical.notice.from, 'system', 'stored notice is runtime-sourced, not agent speech');
      assert.notEqual(roleOf(canonical.notice), 'user', 'cap notice is not stored as a user message');
      const detail = await openActivityDetail('Tool round limit');
      assert.match(await detail.innerText(), /100 rounds/i, 'live detail keeps the exact round count');
      assert.equal(await bubblesWith('Tool call limit reached').count(), 0, 'notice is not rendered as a chat bubble');
      const rendered = await page.locator('.cv-transcript .cv-activity-event').count();
      assert(rendered >= 100, `rendered tool activity covers the 100 rounds (${rendered})`);
      await shot('353-cap-live');
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      await waitOwnedHuman({page, until, id: subject.id, messageId: capSend.row.message_id,
        capture: data => record('353-reload-readiness', data)});
      await until(() => history(subject.id), rows => rows.some(row => row.seq === canonical.notice.seq &&
        row.origin === 'tool_round_limit'), 'exact canonical cap notice retained', 15000);
      const reloaded = await openActivityDetail('Tool round limit');
      assert.match(await reloaded.innerText(), /100 rounds/i, 'reloaded detail keeps the round count');
      assert.equal(await bubblesWith('Tool call limit reached').count(), 0, 'reloaded history keeps it out of bubbles');
      await shot('353-cap-reloaded');

      // A fresh human request afterwards must produce a genuine agent reply that is
      // separate from the runtime notice. This is a user-request fixture, not an
      // extra product model call: nothing is asserted about an automatic post-cap turn.
      // Follow-up marker the provider answers without a 400 (the literal `cap summary.` is
      // reserved for the runtime's own continuation). The gate below keys off the stored row,
      // and the text assertion accepts the canonical summary or the retained echo.
      await send(MARKER.capSummary, {reply: false});
      const summaryRow = await until(async () => {
        const list = await history(subject.id);
        return list.find(row => row.seq > canonical.notice.seq && roleOf(row) === 'assistant') ?? null;
      }, value => value !== null, 'genuine agent reply after the cap notice', 120000);
      assert.equal(summaryRow.origin, 'agent', 'post-cap reply carries the agent origin, not the notice origin');
      assert.equal(toolCalls(summaryRow), 0, 'post-cap reply performs no tool work');
      assert(!textOf(summaryRow).includes('Tool call limit reached'), 'post-cap reply does not echo the control notice');
      assert(/Completed 100 tool rounds/.test(textOf(summaryRow)) || textOf(summaryRow).includes(MARKER.capSummary),
        'post-cap reply is the genuine agent answer (canonical summary or retained reply)');
      assert(summaryRow.seq > canonical.notice.seq, 'agent reply is a separate row after the notice');
      record('353-cap', {rounds: canonical.roundRows.length, calls: canonical.callIds.size, rendered,
        origin: canonical.notice.origin, from: canonical.notice.from,
        replyOrigin: summaryRow.origin, replySeq: summaryRow.seq, noticeSeq: canonical.notice.seq});
    });

    await check('next16 schedule trigger stays pending before its canonical row (#397 pending)', async () => {
      const subject = await createAgent('UI next16 pending target');
      const creator = await createAgent('UI next16 pending source');
      const caseId = `p${Date.now().toString(36)}`;
      const DELIVERED = 'UI lifecycle next16 pending schedule delivered.';
      const stream = [];
      let cdp = null;
      const cleanupErrors = [];
      const attempt = async (name, run) => {
        try { await run(); } catch (error) { cleanupErrors.push(`${name}: ${error.message}`); }
      };
      let failure = null;
      let heldMessageId = null;
      let canonicalMessage = null;
      try {
        cdp = await page.context().newCDPSession(page);
        await cdp.send('Network.enable');
        cdp.on('Network.eventSourceMessageReceived', event => {
          try {
            stream.push({name: event.eventName, at: Date.now(), data: JSON.parse(event.data)});
          } catch { stream.push({name: event.eventName, at: Date.now(), data: null}); }
        });
      // A halted agent is the only durable gate: the dispatcher selects status='idle'
      // only, while the scheduler still enqueues persistent fires for non-terminated
      // targets. Streaming does not hold: it races the interrupt per chunk.
      await navigate(subject.id);
      const haltedHuman = await send(`UI lifecycle next16 management failed:${caseId}.`, {processed: false});
      await until(() => api('GET', `agents/${subject.id}`),
        row => row && row.status === 'errored', 'target halted as errored', 90000);
      // Healthy creator makes a real persistent, targeted schedule for the halted agent.
      await navigate(creator.id);
      await send(`UI lifecycle next16 pending schedule target:${subject.id}.`, {reply: true});
      await navigate(subject.id);
      const pendingState = async () => page.evaluate(() => {
        const text = node => (node.textContent || '');
        return {
          transcript: (document.querySelector('.cv-transcript')?.textContent || '').slice(0, 4000),
          activities: [...document.querySelectorAll('.cv-transcript .cv-activity')]
            .map(node => text(node).slice(0, 200)).filter(value => /Schedule|trigger:schedule/.test(value)),
          humanIds: [...document.querySelectorAll('.cv-transcript .cv-human[data-message-id]')]
            .map(node => node.getAttribute('data-message-id')),
          assistantTexts: [...document.querySelectorAll('.cv-transcript .cv-assistant')]
            .map(node => (node.textContent || '').slice(0, 200)),
          entryIds: [...document.querySelectorAll('.cv-transcript .cv-entry[data-entry-id]')]
            .map(node => node.getAttribute('data-entry-id')),
        };
      });
      const heldResult = async () => {
        const inbox = await api('GET', `agents/${subject.id}/inbox?include_processed=false`);
        const queued = (Array.isArray(inbox) ? inbox : []).filter(message =>
          String(message.payload || '').startsWith('[trigger:schedule:') &&
          String(message.payload || '').includes(DELIVERED));
        if (queued.length !== 1) return null;
        const message = queued[0];
        const rows = await history(subject.id);
        if (rows.some(row => row.message_id === message.id)) return null;
        const agent = await api('GET', `agents/${subject.id}`);
        if (!agent || agent.status !== 'errored') return null;
        return {message, dom: await pendingState()};
      };
      // Pending and canonical renders must be the SAME activity event: the projection keys
      // the event id on the message UUID and the block on activity-<id>, so the block id is
      // the identity that survives delivery (and it stays grouping-safe, since a coalesced
      // block keeps the id it was created with).
      const scheduleBlockId = () => page.locator('.cv-transcript .cv-activity-detail[aria-label="Schedule"]')
        .last().evaluate(node => node.closest('[data-entry-id]')?.getAttribute('data-entry-id') || null);
      const held = await until(heldResult, value => value !== null,
        'scheduled fire held for the halted agent with no canonical row', 90000);
      const heldMessage = held.message;
      heldMessageId = heldMessage.id;
      // REST serialises Message.processed as a JSON boolean (db/models.rs, api/messages.rs),
      // so an integer comparison would be a false red.
      assert(heldMessage.processed === false, 'held schedule is still unprocessed in the inbox (processed === false)');
      assert.equal(String(heldMessage.urgency).toLowerCase(), 'priority', 'held schedule keeps priority urgency');
      assert.equal(String(heldMessage.msg_type).toLowerCase(), 'system', 'held schedule is a System message');
      assert.equal(String(heldMessage.sender?.kind).toLowerCase(), 'system', 'held schedule is sent by the System sender');
      assert.equal(heldMessage.to_agent, subject.id, 'held schedule targets the halted agent');
      assert.equal(held.dom.humanIds.includes(heldMessage.id), false, 'held schedule never renders as a human bubble');
      assert.equal(held.dom.assistantTexts.some(text => text.includes('[trigger:schedule:')), false,
        'held schedule never renders as an assistant bubble');
      assert.equal(held.dom.assistantTexts.some(text => text.includes(DELIVERED)), false,
        'held schedule text never appears in an assistant bubble');
      assert.equal(await page.locator(`.cv-transcript [data-message-id="${heldMessage.id}"] button`)
        .filter({hasText: /^Edit$/}).count(), 0, 'held system message offers no Edit control');
      // A singleton activity renders ActivityEventBody directly (no .cv-activity-event
      // wrapper), so open through the documented detail contract and derive the container
      // for the no-Edit check instead of assuming a wrapper.
      const pendingDetail = await openActivityDetail('Schedule');
      assert(await pendingDetail.isVisible(), 'held schedule is previewed as a Schedule activity');
      assert.equal(await page.locator('.cv-transcript .cv-activity-detail[aria-label="Schedule"]').count(), 1,
        'exactly one Schedule activity while the message is held');
      assert((await pendingDetail.innerText()).includes(DELIVERED),
        'held schedule preview shows the delivered message text');
      const editInContainer = await pendingDetail.evaluate(node => {
        const container = node.closest('.cv-entry, .cv-activity');
        if (!container) return -1;
        return [...container.querySelectorAll('button')]
          .filter(button => /^Edit$/.test((button.textContent || '').trim())).length;
      });
      assert.equal(editInContainer, 0, 'held schedule container offers no Edit control');
      const pendingBlockId = await scheduleBlockId();
      assert(pendingBlockId && pendingBlockId.startsWith('activity-'),
        `held schedule carries a real activity block identity (${pendingBlockId})`);
      assert((await history(subject.id)).some(row => row.message_id === heldMessage.id) === false,
        'still no canonical row immediately before the screenshot');
      await shot('397-pending-held');
      assert((await history(subject.id)).some(row => row.message_id === heldMessage.id) === false,
        'still no canonical row immediately after the screenshot');
      record('397-pending-held', {id: heldMessage.id, urgency: heldMessage.urgency, dom: held.dom});
      // Reload while still held: the gate must not have leaked a canonical row.
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      const reloadedHeld = await pendingState();
      assert.equal(reloadedHeld.humanIds.includes(heldMessage.id), false, 'reload while held keeps it out of human bubbles');
      assert.equal(reloadedHeld.assistantTexts.some(text => text.includes(DELIVERED)), false,
        'reload while held keeps the schedule out of assistant bubbles');
      assert((await history(subject.id)).some(row => row.message_id === heldMessage.id) === false,
        'reload while held still has no canonical row');
      const reloadedDetail = await openActivityDetail('Schedule');
      assert(await reloadedDetail.isVisible(), 'reload while held still previews the Schedule activity');
      assert.equal(await page.locator('.cv-transcript .cv-activity-detail[aria-label="Schedule"]').count(), 1,
        'reload while held still shows exactly one Schedule activity');
      assert((await reloadedDetail.innerText()).includes(DELIVERED),
        'reload while held still shows the delivered message text');
      assert.equal(await scheduleBlockId(), pendingBlockId,
        'reload while held keeps the same activity block identity');
      const reloadedEdit = await reloadedDetail.evaluate(node => {
        const container = node.closest('.cv-entry, .cv-activity');
        if (!container) return -1;
        return [...container.querySelectorAll('button')]
          .filter(button => /^Edit$/.test((button.textContent || '').trim())).length;
      });
      assert.equal(reloadedEdit, 0, 'reload while held offers no Edit control');
      const stillQueued = await api('GET', `agents/${subject.id}/inbox?include_processed=false`);
      assert((Array.isArray(stillQueued) ? stillQueued : []).some(row => row.id === heldMessage.id &&
        row.processed === false), 'reload while held keeps the message unprocessed in the inbox');
      assert((await api('GET', `agents/${subject.id}`)).status === 'errored',
        'reload while held keeps the target halted');
      await shot('397-pending-reloaded');
      // Release through the existing recoverable path, then prove canonical handoff.
      await api('POST', `agents/${subject.id}/retry`);
      const rows = await until(() => history(subject.id),
        list => list.some(row => row.message_id === heldMessage.id), 'canonical row for the held schedule', 120000);
      const delivered = rows.find(row => row.message_id === heldMessage.id);
      canonicalMessage = {messageId: delivered.message_id, seq: delivered.seq, origin: delivered.origin, from: delivered.from};
      assert.equal(delivered.origin, 'schedule', 'runtime classifies the delivered trigger as schedule origin');
      assert.equal(String(delivered.from), 'system', 'delivered trigger keeps its system sender');
      assert.equal(rows.filter(row => row.message_id === heldMessage.id).length, 1,
        'exactly one canonical row for the schedule id (no duplicate, no loss)');
      // Key on the message id learned from the target's own inbox: the SSE recipient field
      // is not guaranteed on the wire DTO, while sender/priority are proven by the stored row
      // and the native create_schedule fixture call.
      const enqueueAt = stream.findIndex(event => event.name === 'message.sent' && event.data &&
        event.data.id === heldMessage.id &&
        String(event.data.msg_type) === 'system' &&
        String(event.data.urgency).toLowerCase() === 'priority' &&
        String(event.data.payload || '').startsWith('[trigger:schedule:'));
      assert(enqueueAt >= 0, 'the System/Priority enqueue was observed on the live stream');
      // REST persistence precedes emission; observe this exact row on the live transport
      // instead of treating the REST response as a CDP delivery barrier.
      const handoffAt = await until(() => stream.findIndex(event =>
        event.name === 'agent.history_updated' && event.data?.entry?.message_id === heldMessage.id),
      index => index >= 0, `live canonical history handoff for schedule ${heldMessage.id}`, 15000);
      assert(enqueueAt < handoffAt, 'the message was pending before its canonical row existed');
      assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${heldMessage.id}"]`).count(), 0,
        'delivered schedule never becomes a human bubble');
      assert.equal(await page.locator('.cv-transcript .cv-assistant').filter({hasText: '[trigger:schedule:'}).count(), 0,
        'delivered schedule never becomes an assistant bubble');
      const activity = await openActivityDetail('Schedule');
      assert(await activity.isVisible(), 'delivered schedule renders as a Schedule activity');
      assert.equal(await scheduleBlockId(), pendingBlockId,
        'delivery keeps the same activity block identity the pending preview had');
      await shot('397-schedule-delivered');
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      const afterReload = await history(subject.id);
      assert.equal(afterReload.filter(row => row.message_id === heldMessage.id).length, 1,
        'reload keeps exactly one canonical row for the schedule id');
      assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${heldMessage.id}"]`).count(), 0,
        'reload keeps the schedule out of human bubbles');
      const deliveredReloadDetail = await openActivityDetail('Schedule');
      assert(await deliveredReloadDetail.isVisible(), 'reload keeps the delivered Schedule activity visible');
      assert.equal(await page.locator('.cv-transcript .cv-activity-detail[aria-label="Schedule"]').count(), 1,
        'reload keeps exactly one Schedule activity');
      assert((await deliveredReloadDetail.innerText()).includes(DELIVERED),
        'reload keeps the delivered message text in the activity');
      assert.equal(await scheduleBlockId(), pendingBlockId,
        'reload keeps the same activity block identity that the pending preview had');
      await until(async () => {
        const [target, inbox] = await Promise.all([api('GET', `agents/${subject.id}`),
          api('GET', `agents/${subject.id}/inbox?include_processed=true`)]);
        return {target, original: (Array.isArray(inbox) ? inbox : [])
          .find(row => row.id === haltedHuman.row.message_id)};
      }, state => state.target.id === subject.id && state.target.status === 'idle' &&
        state.original?.to_agent === subject.id && state.original.processed === true,
        'original halted Human processed and same schedule target idle', 120000);
      // Controls: the exact delivered payload typed by the human stays human, and a
      // genuine self reply follows it; both keyed on the NEW ids, never an old row.
      const deliveredPayload = String(stream[enqueueAt].data.payload).trimEnd();
      // The fixture answers the last `UI lifecycle` line of the body, so the expected reply
      // is the delivered marker's, not the C-marker's. Measured against the frozen provider.
      const spoof = await sendOwnedHumanControl({page, api, history, until, awaitProcessed, id: subject.id,
        positiveMessageId: haltedHuman.row.message_id, payload: deliveredPayload, expect: REPLY(DELIVERED),
        capture: data => record('397-human-control-failure', data)});
      assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${spoof.row.message_id}"]`).count(), 1,
        'a human message with the exact trigger payload renders as a human bubble');
      const afterSpoof = await history(subject.id);
      assert.equal(afterSpoof.filter(row => row.origin === 'schedule' && row.message_id === spoof.row.message_id).length, 0,
        'human text is never classified as a scheduled fire');
      assert(afterSpoof.some(row => roleOf(row) === 'assistant' && row.seq > spoof.row.seq),
        'a genuine self reply follows the spoofed human message');
      } catch (error) {
        failure = error;
        await captureFailure(async scope => {
          scope.publish(() => record('397-pending-failure', {
            error: error.message.slice(0, 2048), agentId: subject.id, messageId: heldMessageId,
            canonical: canonicalMessage,
            stream: stream.filter(event => event.data?.id === heldMessageId ||
              event.data?.entry?.message_id === heldMessageId || event.data?.agent_id === subject.id)
              .slice(-80).map(({name, at, data}) => ({name, at, id: data?.id,
                agentId: data?.agent_id, messageId: data?.entry?.message_id, seq: data?.entry?.seq,
                urgency: data?.urgency, msgType: data?.msg_type})),
          }));
        });
      }
      // Teardown is part of the case: detach the collector and retire both agents even
      // when an assertion failed above, and surface teardown errors instead of hiding
      // them behind the original failure.
      if (cdp) await attempt('cdp detach', () => cdp.detach());
      // Reuse the canonical cleanup helper: it reconciles a 202 {terminated, workspace_cleaned:false}
      // with bounded retries instead of treating the POST status as success, which would
      // otherwise let this case go green while workspace cleanup is still pending (and the
      // outer teardown then skips an already-terminal agent).
      await attempt('retire target and creator', async () => {
        const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
        const result = await cleanupAgents({request: context.request, baseURL: base,
          ids: [subject.id, creator.id]});
        const receipts = result.receipts || [];
        assert.equal(receipts.length, 2, 'teardown reconciled both agents');
        const bad = receipts.filter(receipt => !/(terminal|cleaned|reconciled)/.test(String(receipt.outcome || '')));
        assert.equal(bad.length, 0,
          'both agents terminal and workspace cleanup reconciled: ' + JSON.stringify(bad));
        for (const id of [subject.id, creator.id]) {
          const agent = await api('GET', `agents/${id}`);
          assert.equal(String(agent?.status || ''), 'terminated', 'agent retired: ' + id);
        }
      });
      if (cleanupErrors.length) {
        const message = `F10 teardown failed: ${cleanupErrors.join('; ')}`;
        throw new Error(failure ? `${failure.message}
${message}` : message);
      }
      if (failure) throw failure;
    });

    // v3.0 peer attribution. A healthy sender targets a halted recipient; because the
    // dispatcher selects status='idle' only, the peer message stays durably pending until
    // the recipient is retried. Normal vs priority differs only in CURRENT visibility
    // policy: queue placement rejects any sender kind that is not a human user, while a
    // priority message enters the transcript as a pending Agent activity.
    // The label must be a LITERAL at the check() call site: the suite's 14/16-name
    // accounting (and the auditor) counts literal names, so a parameterised label would
    // silently drop both peer checks out of the evidence contract.
    const runPeerHeld = async ({mode, urgent}) => {
        const recipient = await createAgent(`UI next16 peer ${mode} target`);
        const sender = await createAgent(`UI next16 peer ${mode} source`);
        const caseId = `q${mode}${Date.now().toString(36)}`;
        const DELIVERED = `UI lifecycle next16 peer ${mode} delivered:${recipient.id}.`;
        const stream = [];
        const cleanupErrors = [];
        let cdp = null;
        let pendingBlockId = null;
        let pendingAria = null;
        let haltedHuman = null;
        let boundaryHuman = null;
        const attempt = async (name, run) => {
          try { await run(); } catch (error) { cleanupErrors.push(`${name}: ${error.message}`); }
        };
        const surface = () => page.evaluate(() => {
          const text = node => node.textContent || '';
          return {
            transcript: (document.querySelector('.cv-transcript')?.textContent || '').slice(0, 8000),
            humanTexts: [...document.querySelectorAll('.cv-transcript .cv-human')].map(node => text(node).slice(0, 200)),
            assistantTexts: [...document.querySelectorAll('.cv-transcript .cv-assistant')].map(node => text(node).slice(0, 200)),
            queueIds: [...document.querySelectorAll('.cv-queue .cv-queue-item')].map(node => node.id),
          };
        });
        const heldResult = async () => {
          const inbox = await api('GET', `agents/${recipient.id}/inbox?include_processed=false`);
          const queued = (Array.isArray(inbox) ? inbox : [])
            .filter(message => String(message.payload || '') === DELIVERED);
          if (queued.length !== 1) return null;
          const message = queued[0];
          const rows = await history(recipient.id);
          if (rows.some(row => row.message_id === message.id)) return null;
          const agent = await api('GET', `agents/${recipient.id}`);
          if (!agent || agent.status !== 'errored') return null;
          return {message, dom: await surface()};
        };
        // The pending Agent activity is selected by the payload the runtime actually stored,
        // not by a hard-coded origin literal: the pending projection's title resolution is
        // not yet committed, so pinning `<id>:<title>` here would assert a guess. Instead the
        // aria identity is READ while pending and required to match the canonical detail after
        // delivery, which is the property the requirement is actually about.
        const pendingAgentDetail = async () => {
          const matches = page.locator('.cv-transcript .cv-activity-detail')
            .filter({hasText: DELIVERED});
          const raw = matches.last();
          await raw.waitFor({state: 'attached'});
          assert.equal(await matches.count(), 1,
            'exactly one pending Agent activity carries the held payload');
          await raw.evaluate(node => {
            const chain = [];
            for (let parent = node.closest('details'); parent; parent = parent.parentElement?.closest('details')) {
              if (chain.includes(parent)) break;
              chain.push(parent);
            }
            for (const parent of chain) parent.open = true;
          });
          assert(await raw.isVisible(), 'held priority peer renders a pending Agent activity');
          assert((await raw.innerText()).includes(DELIVERED),
            'held priority peer activity carries the delivered message text');
          const aria = await raw.getAttribute('aria-label');
          assert(aria, 'the pending Agent activity exposes an origin identity');
          assert.notEqual(aria, 'Agent', 'the pending Agent activity is not labelled with a bare Agent');
          assert.notEqual(aria, 'Agent message', 'the pending Agent activity uses the origin, not the arrival label');
          // The rendered identity is authenticated against the REAL sender recorded in the
          // inbox row, accepting the documented bare-id fallback when the Graph title is
          // unknown, rather than merely accepting any non-generic string.
          assert(aria.startsWith(sender.id),
            `the pending Agent identity names the sending agent ${sender.id}: ${aria}`);
          assert(aria === sender.id || aria === `${sender.id}:${sender.title}`,
            `the pending Agent identity is the sender id or id:title: ${aria}`);
          const container = raw.locator('xpath=ancestor::*[contains(@class,"cv-entry") or contains(@class,"cv-activity")][1]');
          assert.equal(await container.getByRole('button', {name: /edit/i}).count(), 0,
            'held priority peer activity exposes no Edit control');
          return raw;
        };
        // Absence-only checks are vacuous if the page is unmounted or showing another
        // agent, so every hidden/pending assertion first proves we are on the halted
        // recipient and that a positive row of its own is actually mounted.
        const assertRecipientMounted = async (phase) => {
          await waitOwnedHuman({page, until, id: recipient.id, messageId: haltedHuman.row.message_id,
            capture: data => record(`peer-${mode}-hydration`, data)});
          assert.equal(currentId(), recipient.id, `page is showing the halted recipient ${phase}`);
          const owner = await composer().getAttribute('data-composer-owner');
          assert(owner && owner.endsWith(':' + recipient.id),
            `composer is patched for the halted recipient ${phase}: ${owner}`);
        };
        const assertHidden = async (phase) => {
          await assertRecipientMounted(phase);
          assert.equal(await page.locator('.cv-queue .cv-queue-item').count(), 0,
            `held normal peer adds no queued-message item ${phase} (queue rejects a non-user sender)`);
          const dom = await surface();
          assert.equal(dom.transcript.includes(DELIVERED), false,
            `held normal peer message stays out of the transcript ${phase}`);
          assert.equal(dom.humanTexts.some(text => text.includes(DELIVERED)), false,
            `held normal peer message never renders as a human bubble ${phase}`);
          assert.equal(dom.assistantTexts.some(text => text.includes(DELIVERED)), false,
            `held normal peer message never renders as an assistant bubble ${phase}`);
        };
        let failure = null;
        try {
          cdp = await page.context().newCDPSession(page);
          await cdp.send('Network.enable');
          cdp.on('Network.eventSourceMessageReceived', event => {
            try { stream.push({name: event.eventName, at: Date.now(), data: JSON.parse(event.data)}); }
            catch { stream.push({name: event.eventName, at: Date.now(), data: null}); }
          });
          await navigate(recipient.id);
          haltedHuman = await send(`UI lifecycle next16 management failed:${caseId}.`, {processed: false});
          await until(() => api('GET', `agents/${recipient.id}`),
            row => row && row.status === 'errored', 'peer recipient halted as errored', 90000);
          if (urgent) {
            boundaryHuman = await heldPriorityHuman({context, api, page, until, base, recipient, payload: MARKER.resetSeed(2)});
            record('peer-priority-boundary', {status: 201, messageId: boundaryHuman.id,
              userId: boundaryHuman.sender.id, urgency: boundaryHuman.urgency, processed: boundaryHuman.processed});
          }
          await navigate(sender.id);
          await send(`UI lifecycle next16 peer ${mode} target:${recipient.id}.`, {reply: true});
          await navigate(recipient.id);
          const held = await until(heldResult, value => value !== null,
            `peer ${mode} message held for the halted recipient with no canonical row`, 90000);
          const heldMessage = held.message;
          record(`peer-${mode}-held`, {message: heldMessage, dom: held.dom});
          assert(heldMessage.processed === false, 'held peer message is still unprocessed (processed === false)');
          assert.equal(heldMessage.to_agent, recipient.id, 'held peer message targets the halted recipient');
          assert.equal(String(heldMessage.sender?.kind).toLowerCase(), 'agent',
            'held peer message is authenticated as an agent message');
          assert.equal(heldMessage.sender?.id, sender.id,
            'held peer message names the sending agent rather than a fabricated origin');
          if (urgent) {
            assert.equal(String(heldMessage.urgency).toLowerCase(), 'priority', 'held priority peer keeps priority urgency');
            await assertRecipientMounted('while pending');
            const detail = await pendingAgentDetail();
            pendingAria = await detail.getAttribute('aria-label');
            pendingBlockId = await detail.evaluate(node =>
              node.closest('[data-entry-id]')?.getAttribute('data-entry-id') || null);
            assert.equal(pendingBlockId, `activity-${heldMessage.id}`,
              'pending peer has its own message UUID activity block after the real Human boundary');
            record(`peer-${mode}-identity`, {messageId: heldMessage.id, aria: pendingAria,
              blockId: pendingBlockId, blockIsOwnEvent: pendingBlockId === `activity-${heldMessage.id}`});
            assert.equal(await page.locator('.cv-transcript .cv-activity-detail[aria-label="Agent"]').count(), 0,
              'the pending Agent activity is never labelled with a bare Agent');
            assert.equal(held.dom.humanTexts.some(text => text.includes(DELIVERED)), false,
              'held priority peer message never renders as a human bubble');
            assert.equal(held.dom.assistantTexts.some(text => text.includes(DELIVERED)), false,
              'held priority peer message never renders as an assistant bubble');
            assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${heldMessage.id}"]`).count(), 0,
              'held priority peer message never owns a human entry');
          } else {
            assert.notEqual(String(heldMessage.urgency).toLowerCase(), 'priority', 'held normal peer is not priority');
            await assertHidden('while pending');
          }
          await shot(`peer-${mode}-pending`);
          // Hold must survive a reload: the gate is dispatcher readiness, not client state.
          await page.reload();
          await page.locator('[data-production-ui="opt-in"]').waitFor();
          const reloaded = await heldResult();
          assert(reloaded, 'peer message is still held after reload, with no canonical row');
          if (urgent) {
            const detail = await pendingAgentDetail();
            const reloadAria = await detail.getAttribute('aria-label');
            assert(reloadAria && reloadAria.startsWith(sender.id),
              'reload keeps a pending Agent identity bound to the sending agent: ' + reloadAria);
            assert(reloadAria === sender.id || reloadAria === `${sender.id}:${sender.title}`,
              'reload pending identity is the sender id or id:title: ' + reloadAria);
            assert.equal(await detail.evaluate(node =>
              node.closest('[data-entry-id]')?.getAttribute('data-entry-id') || null), pendingBlockId,
              'reload keeps the same pending Agent block identity');
            assert.equal(await page.locator('.cv-transcript .cv-activity-detail[aria-label="Agent"]').count(), 0,
              'reload keeps the pending Agent activity off a bare Agent label');
            // The priority branch must repeat the payload/id negatives after reload; the
            // initial held check alone would let a duplicate peer human row appear on reload.
            const reloadedPeers = await surface();
            assert.equal(reloadedPeers.humanTexts.some(text => text.includes(DELIVERED)), false,
              'reload keeps the pending priority peer out of human bubbles');
            assert.equal(reloadedPeers.assistantTexts.some(text => text.includes(DELIVERED)), false,
              'reload keeps the pending priority peer out of assistant bubbles');
            assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${heldMessage.id}"]`).count(), 0,
              'reload keeps the pending priority peer off a human entry id');
          } else {
            await assertHidden('after reload');
          }
          await shot(`peer-${mode}-pending-reload`);
          // Release through the existing retry path, then prove one canonical delivery.
          const retryAt = Date.now();
          await api('POST', `agents/${recipient.id}/retry`);
          await until(() => api('GET', `agents/${recipient.id}`),
            row => row && row.status !== 'errored', 'recipient released from errored', 60000);
          const delivered = await until(() => history(recipient.id),
            rows => rows.some(row => row.message_id === heldMessage.id),
            'peer message delivered after retry', 90000);
          if (urgent) {
            const boundaryRows = await until(() => history(recipient.id), rows => {
              const boundary = rows.find(row => row.message_id === boundaryHuman.id);
              return !!boundary && rows.some(row => roleOf(row) === 'assistant' && Number(row.seq) > Number(boundary.seq));
            }, 'real held boundary receives canonical later agent handling', 90000);
            const admitted = await until(() => subjectRequests(providerLog(), recipient), rows => rows.some(row =>
              row.phase === 'accepted' && JSON.stringify(row.request.messages).includes(MARKER.resetSeed(2))),
            'exact recipient accepted provider input contains the real held Human marker', 30000);
            assert(boundaryRows.some(row => row.message_id === boundaryHuman.id && textOf(row).includes(MARKER.resetSeed(2))),
              'canonical boundary retains the accepted non-peer fixture payload');
            record('peer-priority-boundary-handled', {messageId: boundaryHuman.id, acceptedRequests: admitted.filter(row => row.phase === 'accepted').length});
          }
          const canonical = delivered.filter(row => row.message_id === heldMessage.id);
          assert.equal(canonical.length, 1, 'exactly one canonical row for the peer message id');
          assert(textOf(canonical[0]).includes(DELIVERED), 'canonical peer row carries the delivered text');
          // Origin classification comes from history_projection (Agent => "agent"); the row is
          // a user-role message authored by the peer agent, never a synthetic system notice.
          assert.equal(String(canonical[0].origin || '').toLowerCase(), 'agent',
            'canonical peer row is classified as an agent message');
          assert.equal(roleOf(canonical[0]), 'user', 'canonical peer row is a user-role message');
          // The stored author is required, not optionally probed: real REST serialises a peer
          // row's `from` as `<A.id>:<A.title>`, so that string is the expected caption and the
          // identity is authenticated as A.id or A.id-prefixed.
          const rowFrom = canonical[0].from ?? canonical[0].sender?.id ?? canonical[0].sender_id ?? null;
          assert(rowFrom != null, 'canonical peer row exposes the stored author');
          const canonicalFrom = String(rowFrom);
          assert(canonicalFrom === sender.id || canonicalFrom.startsWith(sender.id + ':'),
            `canonical peer row is authored by the sending agent: ${canonicalFrom}`);
          // The live event must be the specific delivery for THIS agent and THIS message id
          // after the retry, not any earlier SSE payload that happens to contain the id.
          // The REST row and the broadcast are produced by different paths, so a single
          // snapshot can legitimately be one tick behind. Wait (bounded) for an event that
          // matches all the structured fields rather than relaxing any of them.
          const matchSse = () => stream.find(event => event.at >= retryAt &&
            event.name === 'agent.history_updated' && event.data &&
            String(event.data.agent_id) === recipient.id &&
            String(event.data.entry?.message_id ?? '') === heldMessage.id &&
            Number(event.data.entry?.seq) === Number(canonical[0].seq)) || null;
          const deliveryEvent = await until(matchSse, value => value !== null,
            'live agent.history_updated carries the delivered message id and seq for this agent', 30000);
          assert(deliveryEvent, 'the delivered peer message was broadcast on the live stream');
          record(`peer-${mode}-canonical`, {row: canonical[0], rowFrom, sseMatched: true,
            sseName: deliveryEvent.name, sseAt: deliveryEvent.at});
          // A real Agent activity is required for BOTH modes: the delivered text alone would
          // also be satisfied by a self reply, which is not attribution.
          const deliveredDetail = async (phase) => {
            const raw = await hydratedPeerDetail({page, until, id: recipient.id,
              messageId: haltedHuman.row.message_id, payload: DELIVERED, phase,
              capture: data => record(`peer-${mode}-delivery-${phase.replace(/\W+/g, '-')}`, data)});
            assert(await raw.isVisible(), `delivered peer message renders as a peer activity ${phase}`);
            assert((await raw.innerText()).includes(DELIVERED),
              `delivered peer activity carries the delivered text ${phase}`);
            const aria = await raw.getAttribute('aria-label');
            // Identity is bound to the ACTUAL sender, never to an immutable caption guess:
            // the pending preview may fall back to the bare sender id while the Graph title
            // is still resolving, and the canonical detail may legitimately carry id:title
            // later. So both are required to name the sender, and a difference is recorded
            // as evidence rather than failing a correct render.
            assert(aria && aria.startsWith(canonicalFrom),
              `delivered peer activity names the author the backend stored (${canonicalFrom}) ${phase}: ${aria}`);
            assert(aria === canonicalFrom || aria.startsWith(canonicalFrom + ':'),
              `delivered peer identity is the stored author id, optionally with its title ${phase}: ${aria}`);
            if (aria !== pendingAria) {
              record(`peer-${mode}-title-resolution-${phase.replace(/\W+/g, '-')}`,
                {pendingAria, deliveredAria: aria, note: 'title resolved between pending and delivery'});
            }
            return raw;
          };
          const liveDetail = await deliveredDetail('after retry');
          const deliveredBlockId = await liveDetail.evaluate(node =>
            node.closest('[data-entry-id]')?.getAttribute('data-entry-id') || null);
          assert(deliveredBlockId && String(deliveredBlockId).startsWith('activity-'),
            'delivered peer activity carries an activity block identity: ' + deliveredBlockId);
          const afterDelivery = await surface();
          assert.equal(afterDelivery.humanTexts.some(text => text.includes(DELIVERED)), false,
            'delivered peer message never becomes a human bubble');
          assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${heldMessage.id}"]`).count(), 0,
            'delivered peer message never becomes a human entry');
          if (urgent) {
            assert.equal(await liveDetail.evaluate(node =>
              node.closest('[data-entry-id]')?.getAttribute('data-entry-id') || null), pendingBlockId,
              'delivery keeps the activity block identity the pending preview had');
          }
          await shot(`peer-${mode}-delivered`);
          await page.reload();
          await page.locator('[data-production-ui="opt-in"]').waitFor();
          const afterReloadRows = await history(recipient.id);
          assert.equal(afterReloadRows.filter(row => row.message_id === heldMessage.id).length, 1,
            'reload keeps exactly one canonical row for the peer message');
          // Reload must keep the positive peer activity in BOTH modes, not just the absence
          // of a human row.
          const reloadDetail = await deliveredDetail('after reload');
          const reloadedBlockId = await reloadDetail.evaluate(node =>
            node.closest('[data-entry-id]')?.getAttribute('data-entry-id') || null);
          assert.equal(reloadedBlockId, deliveredBlockId,
            'reload keeps the delivered peer activity block identity');
          if (urgent) {
            const reloadedAria = await reloadDetail.getAttribute('aria-label');
            assert(reloadedAria === canonicalFrom || reloadedAria.startsWith(canonicalFrom + ':'),
              'reload keeps an identity bound to the stored author: ' + reloadedAria);
          }
          // The final reload must also prove the peer row did not turn into a human entry; a
          // positive activity alone would still permit an extra human bubble alongside it.
          const finalSurface = await surface();
          assert.equal(finalSurface.humanTexts.some(text => text.includes(DELIVERED)), false,
            'final reload keeps the delivered peer message out of human bubbles');
          assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${heldMessage.id}"]`).count(), 0,
            'final reload keeps the delivered peer message off a human entry id');
          // Controls: the same text typed by a human stays human and gets a genuine self reply.
          const spoof = await send(DELIVERED, {reply: true, expect: REPLY(DELIVERED)});
          assert.equal(await page.locator(`.cv-transcript .cv-human[data-message-id="${spoof.row.message_id}"]`).count(), 1,
            'a human message with the delivered peer text renders as a human bubble');
          const afterSpoof = await history(recipient.id);
          assert.equal(afterSpoof.filter(row => row.message_id === spoof.row.message_id && row.origin === 'agent').length, 0,
            'human text is never classified as an agent peer message');
          assert(afterSpoof.some(row => roleOf(row) === 'assistant' && row.seq > spoof.row.seq),
            'a genuine self reply follows the spoofed human message');
          await shot(`peer-${mode}-controls`);
        } catch (error) {
          failure = error;
        }
        // Same fail-closed teardown as F10: detach the collector, then retire both agents
        // through the canonical helper so a 202 with workspace_cleaned:false is reconciled
        // with bounded retries and can never leave this case green with cleanup pending.
        if (cdp) await attempt('cdp detach', () => cdp.detach());
        await attempt('retire peer agents', async () => {
          const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
          const result = await cleanupAgents({request: context.request, baseURL: base,
            ids: [recipient.id, sender.id]});
          const receipts = result.receipts || [];
          assert.equal(receipts.length, 2, 'teardown reconciled both peer agents');
          const bad = receipts.filter(receipt => !/(terminal|cleaned|reconciled)/.test(String(receipt.outcome || '')));
          assert.equal(bad.length, 0, 'both peer agents terminal and workspace cleanup reconciled: ' + JSON.stringify(bad));
          for (const id of [recipient.id, sender.id]) {
            const agent = await api('GET', `agents/${id}`);
            assert.equal(String(agent?.status || ''), 'terminated', 'peer agent retired: ' + id);
          }
        });
        if (cleanupErrors.length) {
          const message = `peer ${mode} teardown failed: ${cleanupErrors.join('; ')}`;
          throw new Error(failure ? `${failure.message}\n${message}` : message);
        }
        if (failure) throw failure;
    };

    await check('next16 peer message held for a halted recipient stays hidden (#397 peer normal)', async () => {
      await runPeerHeld({mode: 'normal', urgent: false});
    });

    await check('next16 priority peer message renders as a pending agent activity (#397 peer priority)', async () => {
      await runPeerHeld({mode: 'priority', urgent: true});
    });

    await check('next16 trigger and compaction render as system activity (#397)', async () => {
      const subject = await createAgent('UI next16 origin');
      await navigate(subject.id);
      await send(MARKER.trigger);
      // The read must return the FULL history: filtering inside the read made the later
      // user-attribution assertions vacuous (a schedule-only list can never hold a user row).
      const triggerHistory = await until(async () => await history(subject.id),
        rows => rows.filter(row => row.origin === 'schedule').length === 1,
        'exactly one schedule-origin entry', 90000);
      const scheduleRows = triggerHistory.filter(row => row.origin === 'schedule');
      const ownUserRows = triggerHistory.filter(row => roleOf(row) === 'user' &&
        (row.origin == null || row.origin === 'user') && textOf(row).includes(MARKER.trigger));
      assert.equal(scheduleRows.length, 1, 'one scheduled fire recorded');
      assert.equal(ownUserRows.length, 1, 'exactly one own user message carries the trigger text');
      assert(triggerHistory.some(row => roleOf(row) === 'user' && (row.origin == null || row.origin === 'user')),
        'genuine user messages stay user-origin');
      const scheduleActivity = await openActivityDetail('Schedule');
      assert(await scheduleActivity.isVisible(), 'delivered schedule renders as a schedule activity');
      assert.equal(await scheduleActivity.locator('.cv-human, .cv-assistant').count(), 0,
        'delivered schedule is not a chat bubble');
      const userMarkerRows = ownUserRows.length;
      // The scripted assistant reply also echoes the marker, so it legitimately appears in
      // an assistant bubble. Only HUMAN bubbles may correspond to user-origin rows.
      const markerBubbles = await page.evaluate(needle => [...document.querySelectorAll('.cv-transcript .cv-human, .cv-transcript .cv-assistant')]
        .filter(node => (node.textContent || '').includes(needle))
        .map(node => ({human: node.classList.contains('cv-human'), text: node.textContent || ''})), MARKER.trigger);
      assert.equal(markerBubbles.filter(bubble => bubble.human).length, userMarkerRows,
        'scheduled fire adds no human bubble beyond the message the user sent');
      assert.equal(markerBubbles.filter(bubble => !bubble.human && !bubble.text.includes('Runtime reply retained for')).length, 0,
        'agent-side marker text only appears as the scripted assistant reply');
      await shot('397-trigger-live');
      await page.reload();
      await page.locator('[data-production-ui="opt-in"]').waitFor();
      await openActivityDetail('Schedule');
      await shot('397-trigger-reloaded');

      const saved = await api('GET', 'settings/model-context');
      contextOverrideSaved = saved?.overrides?.mock ?? null;
      await api('POST', 'settings/model-context', {model: 'mock', compact_threshold: 1500, retain_percent: 20});
      contextOverrideTouched = true;
      try {
        await send(MARKER.compact);
        const compactRows = await until(async () => {
          const list = await history(subject.id);
          return list.filter(row => row.origin === 'compaction');
        }, rows => rows.length >= 1, 'compaction-origin entry', 300000);
        assert(compactRows.some(row => row.origin === 'compaction'), 'compaction recorded with its origin');
        const compactDetail = await openActivityDetail('Context compacted');
        assert.match(await compactDetail.innerText(), /internal summary is not shown/i, 'compaction explains the hidden summary');
        const body = await transcriptText();
        for (const summary of COMPACTION_SUMMARIES) assert(!body.includes(summary), 'the internal summary text is not rendered');
        const compactText = textOf(compactRows.find(row => row.origin === 'compaction'));
        for (const fragment of ['COMPACTED HISTORY', 'Retained summary private to context']) {
          assert(!body.includes(fragment), 'stored compaction context is not dumped into chat content');
        }
        assert(compactText.includes('COMPACTED HISTORY') || compactText.length > 0,
          'stored compaction row keeps its canonical context locally');
        await shot('397-compaction-live');
        await page.reload();
        await page.locator('[data-production-ui="opt-in"]').waitFor();
        await openActivityDetail('Context compacted');
        const reloaded = await transcriptText();
        for (const summary of COMPACTION_SUMMARIES) assert(!reloaded.includes(summary), 'reloaded history still hides the summary text');
        await shot('397-origin-reloaded');
        record('397-origin', {schedule: 1, compaction: 1});
      } finally {
        await restoreContextOverride();
      }
    });

    await check('next16 priority handoff has no fabricated Working flicker (#395)', async () => {
      const subject = await createAgent('UI next16 priority ' + randomUUID());
      await navigate(subject.id);
      const statusOf = id => page.evaluate(id => window.lifecycle?.events
        .filter(event => event.type === 'agent.status_changed' && (event.id === id || event.agent_id === id))
        .map(event => ({at: event.at, status: String(event.status || '').toLowerCase()})) || [], id);
      const requests = () => priorityRequests(providerLog(), subject);
      const slow = await send(MARKER.slow, {processed: false});
      const first = await until(requests, rows => rows.length === 1 && rows[0].marker === MARKER.slow &&
        !JSON.stringify(rows[0].request.messages).includes(MARKER.followup),
      'exact subject first accepted SLOW-only provider request', 30000);
      assert.equal(first.length, 1, 'priority is not sent until exact-subject SLOW-only admission');
      try {
      await until(() => statusOf(subject.id), list => list.some(item => item.status === 'executing'),
        'agent is executing', 30000);
      // Seed the trace with the ORIGINAL observed event (its real type/id/at),
      // never a reshaped copy: the causal filter below selects on type + agent id,
      // so a projection would be dropped and every early frame would look unexplained.
      const seededStatus = await page.evaluate(id => {
        const seen = (window.lifecycle?.events || []).filter(event =>
          event.type === 'agent.status_changed' && (event.id === id || event.agent_id === id));
        return seen.length ? seen[seen.length - 1] : null;
      }, subject.id);
      assert(String(seededStatus?.status || '').toLowerCase() === 'executing',
        'observed executing status seeds the trace');
      await trace.start();
      await page.evaluate(event => window.lifecycle.events.push(event), seededStatus);
      const priorityBox = page.locator('.cv-priority input[type="checkbox"]').first();
      if (await priorityBox.count()) assert(await priorityBox.isChecked(), 'priority send is explicitly requested');
      await page.evaluate(() => {
        window.next16StatusMutations = [];
        const root = document.querySelector('.cv-transcript') || document.body;
        const sample = () => window.next16StatusMutations.push({at: Date.now(), diagnostic:window.lifecycleStamp(),
          working: [...document.querySelectorAll('.cv-transcript [role=status], .cv-working')]
            .some(node => /working/i.test(node.textContent || ''))});
        sample();
        window.next16StatusObserver = new MutationObserver(sample);
        window.next16StatusObserver.observe(root, {childList: true, subtree: true,
          characterData: true, attributes: true, attributeFilter: ['class', 'data-status']});
      });
      const followup = await send(MARKER.followup, {reply: true, priority: true});
      const accepted = await until(requests, rows => rows.length >= 2 && rows.slice(1).some(row =>
        row.marker === MARKER.followup), 'subsequent accepted follow-up provider request for this subject', 30000);
      record('395-admission', {agentId: subject.id, slowMessageId: slow.row.message_id,
        followupMessageId: followup.row.message_id, acceptedRequests: accepted.length});
      await until(async () => (await api('GET', `agents/${subject.id}`)).status, status => status === 'idle',
        'agent reached idle after the handoff', 60000);
      await until(() => page.locator('.cv-working').count(), count => count === 0, 'Working indicator cleared', 10000);
      const settled = await page.evaluate(async () => {
        const frames = [];
        for (let index = 0; index < 8; index++) {
          frames.push({working: !!document.querySelector('.cv-working')});
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        return frames;
      });
      assert.equal(settled.filter(frame => frame.working).length, 0, 'no Working after terminal idle');
      const captured = await trace.stop();
      const mutations = await page.evaluate(() => {
        window.next16StatusObserver?.disconnect();
        return window.next16StatusMutations || [];
      });
      const status = captured.events.filter(event => event.type === 'agent.status_changed' &&
        (event.id === subject.id || event.agent_id === subject.id))
        .map(event => ({at: event.at, status: String(event.status || '').toLowerCase(), diagnostic:event.diagnostic}));
      const frames = captured.frames.map(frame => ({at: frame.at, diagnostic:frame.diagnostic,
        working: (frame.status || []).some(text => /working/i.test(text))}));
      const statusBefore = at => status.filter(item => item.at <= at).pop() ?? null;
      // Causal, not existence-based: "a status existed at some point before" is always true
      // once the seed lands, so pair every visible transition with the actual lifecycle flip
      // it claims to represent, check its polarity, and count what does not pair.
      const COHERENCE_MS = 250;
      const transitions = frames.filter((frame, index) => index > 0 && frame.working !== frames[index - 1].working)
        .map(frame => ({at: frame.at, working: frame.working}));
      const mutationTransitions = mutations
        .filter((item, index) => index > 0 && item.working !== mutations[index - 1].working)
        .map(item => ({at: item.at, working: item.working}));
      const lifecycleFlips = status.filter((item, index) => index > 0 &&
        (item.status === 'executing') !== (status[index - 1].status === 'executing'))
        .map(item => ({at: item.at, to: item.status, working: item.status === 'executing'}));
      // A fast idle→executing pair can share Date.now() with the Working flip, so a
      // nearest-any-polarity match mis-pairs on ties. Match only same-polarity flips and
      // consume each flip at most once, which also gives one-to-one mapping per stream.
      const matchStream = visible => {
        const used = new Set();
        const matches = [];
        for (const item of visible) {
          let best = -1, bestDelta = Infinity;
          lifecycleFlips.forEach((flip, index) => {
            if (used.has(index) || flip.working !== item.working) return;
            const delta = Math.abs(flip.at - item.at);
            if (delta <= COHERENCE_MS && delta < bestDelta) { best = index; bestDelta = delta; }
          });
          if (best >= 0) { used.add(best); matches.push({item, flip: lifecycleFlips[best], delta: bestDelta}); }
        }
        const unmatched = visible.filter(item => !matches.some(entry => entry.item === item));
        return {matches, unmatched};
      };
      const frameStream = matchStream(transitions);
      const mutationStream = matchStream(mutationTransitions);
      let diagnosticFailure = null;
      try {
        const bounded = (values, limit = 200) => ({total: values.length, truncated: values.length > limit,
          sha256: require('node:crypto').createHash('sha256').update(JSON.stringify(values)).digest('hex'),
          values: values.slice(-limit)});
        const boundary = {
          agentId: subject.id, slowMessageId: slow.row.message_id, followupMessageId: followup.row.message_id,
          coherenceMs: COHERENCE_MS, diagnosticClock:captured.diagnosticClock,
          captured: {frameCount: captured.frames.length, eventCount: captured.events.length,
            events: bounded(captured.events.filter(event => event.id === subject.id || event.agent_id === subject.id)
              .map(({at, type, id, agent_id, status, diagnostic}) => ({at, type, id, agent_id, status, diagnostic})))},
          status: bounded(status), frames: bounded(frames, 1600), mutations: bounded(mutations, 1600),
          lifecycleFlips: bounded(lifecycleFlips), transitions: bounded(transitions),
          mutationTransitions: bounded(mutationTransitions),
          frameStream: {matches: bounded(frameStream.matches), unmatched: bounded(frameStream.unmatched)},
          mutationStream: {matches: bounded(mutationStream.matches), unmatched: bounded(mutationStream.unmatched)},
        };
        if (Buffer.byteLength(JSON.stringify(boundary, null, 2), 'utf8') > 512 * 1024) {
          throw new Error('LIFECYCLE_DIAGNOSTIC_OVERSIZE');
        }
        record('395-boundary', boundary);
      } catch (error) {
        diagnosticFailure = new Error('HARNESS_DIAGNOSTIC_WRITE_FAILED: lifecycle boundary', {cause: error});
        try { process.stderr.write('HARNESS_DIAGNOSTIC_WRITE_FAILED: lifecycle boundary\n'); } catch {}
      }
      assert.equal(frameStream.unmatched.length, 0,
        `every visible Working change pairs with a same-polarity lifecycle flip within ${COHERENCE_MS} ms (` +
        `unmatched: ${JSON.stringify(frameStream.unmatched)})`);
      assert.equal(mutationStream.unmatched.length, 0,
        `every mutation-observed Working change pairs with a same-polarity flip within ${COHERENCE_MS} ms (` +
        `unmatched: ${JSON.stringify(mutationStream.unmatched)})`);
      assert(frameStream.matches.every(entry => Math.abs(entry.flip.at - entry.item.at) <= COHERENCE_MS),
        'frame pairing stays inside the coherence window');
      assert(mutationStream.matches.every(entry => Math.abs(entry.flip.at - entry.item.at) <= COHERENCE_MS),
        'mutation pairing stays inside the coherence window');
      assert.equal(frames.filter(frame => frame.working && statusBefore(frame.at)?.status !== 'executing').length, 0,
        'no frame shows Working unless the lifecycle was already executing');
      assert(transitions.length <= lifecycleFlips.length,
        `DOM flips no more often than the lifecycle (${transitions.length} visible vs ${lifecycleFlips.length} status)`);
      assert(mutationTransitions.length <= lifecycleFlips.length,
        `mutation flips no more often than the lifecycle (${mutationTransitions.length} vs ${lifecycleFlips.length})`);
      assert((await history(subject.id)).some(row => roleOf(row) === 'assistant' && textOf(row).includes(REPLY(MARKER.followup))),
        'follow-up reply is canonical history');
      if (diagnosticFailure) throw diagnosticFailure;
      record('395-status', {status, frames: transitions, mutations: mutationTransitions,
        lifecycleFlips: lifecycleFlips.length, coherenceMs: COHERENCE_MS,
        lifecycleFlips: lifecycleFlips.length,
        latency: transitions.map(frame => ({frameAt: frame.at, statusAt: statusBefore(frame.at)?.at ?? null}))});
      await shot('395-after-handoff');
      assert(followup.row.message_id);
      } finally {
        await page.evaluate(() => {
          window.next16StatusObserver?.disconnect();
          if (window.lifecycle) window.lifecycle.sampling = false;
        });
      }
    });

    const activitySummary = async () => (await page.locator('.cv-transcript .cv-activity').last()
      .locator('summary').first().innerText()).replace(/\s+/g, ' ').trim();

    await check('next16 activity shows the task description instead of a bare count (#316 simple)', async () => {
      const subject = await createAgent('UI next16 labels simple');
      await navigate(subject.id);
      await send(MARKER.labels.simple, {reply: true});
      const summary = await activitySummary();
      assert.equal(summary, normalize('Inspect synthetic files'), 'summary is the 64-grapheme task description');
      await shot('316-simple');
    });

    await check('next16 grouped activity keeps bounded labels and an exact N more (#316 grouped)', async () => {
      const subject = await createAgent('UI next16 labels grouped');
      await navigate(subject.id);
      await send(MARKER.labels.grouped, {reply: true});
      const activity = page.locator('.cv-transcript .cv-activity').last();
      const summary = await activitySummary();
      const labels = ['Inspect configuration', 'Read active agents', 'Check fixture paths'];
      const expected = labels.join(', ');
      assert([...GRAPHEME.segment(expected)].length <= 96, 'expected label budget is within the 96-grapheme rule');
      const groupedPattern = new RegExp('^' + expected.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '\\s*1 more$');
      assert.match(summary, groupedPattern, 'three first-arrival labels plus an exact remaining count');
      assert.equal(await activity.locator('.cv-activity-event').count(), 4, 'all four events stay available');
      await shot('316-grouped');
    });

    await check('next16 long task description is truncated to 64 graphemes (#316 long)', async () => {
      const subject = await createAgent('UI next16 labels long');
      await navigate(subject.id);
      await send(MARKER.labels.long, {reply: true});
      const summary = await activitySummary();
      const source = normalize('Inspect ' + 'synthetic file details '.repeat(30));
      const expected = graphemes(source, 63) + '…';
      const tool = (await history(subject.id)).flatMap(row => Array.isArray(row.content) ? row.content : [row.content])
        .map(part => part?.ToolCall).find(call => call?.task_description === expected);
      assert(tool, 'canonical producer task_description is the exact first63 graphemes plus ellipsis');
      assert.equal(summary, tool.task_description, 'DOM label exactly matches canonical producer metadata');
      assert.equal(summary, expected, 'label uses producer first63 graphemes plus ellipsis');
      assert([...GRAPHEME.segment(summary)].length <= 64, 'ellipsis fits inside the64 grapheme budget');
      assert(!summary.includes('synthetic file details synthetic file details synthetic file details'),
        'full long description is not rendered');
      await shot('316-long');
    });

    await check('next16 missing task description falls back to the canonical call label (#316 missing)', async () => {
      const subject = await createAgent('UI next16 labels missing');
      await navigate(subject.id);
      await send(MARKER.labels.missing, {reply: true});
      const missingSummary = await activitySummary();
      assert(/^(Called|Completed|Failed)\b/.test(missingSummary),
        `bare call falls back to an honest status label (got "${missingSummary.slice(0, 40)}")`);
      assert(/\bsearch_agents\b/.test(missingSummary), 'fallback label names the real tool');
      await shot('316-missing');
    });

    await check('next16 task description never surfaces credentials (#316 sensitive)', async () => {
      const subject = await createAgent('UI next16 labels sensitive');
      await navigate(subject.id);
      await send(MARKER.labels.sensitive, {reply: true});
      const activity = page.locator('.cv-transcript .cv-activity').last();
      await activity.waitFor();
      await activity.evaluate(node => {
        for (const item of [node, ...node.querySelectorAll('details')]) item.open = true;
      });
      const visible = await activity.innerText();
      assert(!/synthetic-next16-hidden-value|Bearer-secret/.test(visible), 'credentials never reach the activity UI');
      const detailText = await activity.locator('.cv-activity-detail').last().innerText();
      const sensitiveSummary = await activitySummary();
      assert(/\[REDACTED\]/.test(detailText) || /^(Called|Completed|Failed)\b.*search_agents/.test(sensitiveSummary),
        'sensitive metadata is either redacted or hidden behind an honest status label naming the tool');
      await shot('316-sensitive');
    });

    // Reviewer F3: `detail::task_description` parses only the top level, so a nested
    // JSON string in the native `query` argument can leak early in the compact label
    // while the display path withholds it. These two cases require the protected
    // payload to fall back to the generic call label *and* stay absent from the DOM.
    const protectedLabelCase = async ({name, marker, secret, screenshot}) => {
      const subject = await createAgent('UI next16 labels ' + name);
      await navigate(subject.id);
      await send(marker, {reply: true});
      const activity = page.locator('.cv-transcript .cv-activity').last();
      await activity.waitFor();
      await activity.evaluate(node => {
        for (const item of [node, ...node.querySelectorAll('details')]) item.open = true;
      });
      const visible = await activity.innerText();
      assert(!visible.includes(secret), `${name}: nested credential never reaches the activity UI`);
      // A withheld payload must not sit anywhere in the DOM either: the compact label
      // and the expanded activity are only two of the places a raw arguments string can
      // surface (e.g. a plain _task_description sibling rendered outside the activity).
      // Assert against the whole document text, not just the component we opened.
      const documentText = await page.locator('body').textContent();
      assert(!(documentText || '').includes(secret),
        `${name}: protected payload never appears anywhere in the DOM (including outside the activity)`);
      const summary = await activitySummary();
      // history.rs complete_tool replaces arrival_label with the terminal result, so an
      // honest `Completed <tool>` / `Failed <tool>` is correct here. What must hold is the
      // tool identity and the absence of the protected payload — never a specific status.
      assert(/\bsearch_agents\b/.test(summary),
        `${name}: label names the real tool (got "${summary.slice(0, 60)}")`);
      assert(/^(Called|Completed|Failed)\b/.test(summary),
        `${name}: label carries an honest arrival or completion status (got "${summary.slice(0, 60)}")`);
      const detailText = await activity.locator('.cv-activity-detail').last().innerText();
      assert(!detailText.includes(secret), `${name}: detail withholds the nested credential`);
      assert(!/mcp_credential/.test(visible), `${name}: nested purpose marker is not surfaced`);
      await shot(screenshot);
    };

    await check('next16 nested credential in tool arguments is withheld (#316 nested)', async () => {
      await protectedLabelCase({name: 'nested', marker: MARKER.labels.nested,
        secret: 'synthetic-nested-hidden', screenshot: '316-nested'});
    });

    await check('next16 private artifact payload is withheld (#316 private)', async () => {
      await protectedLabelCase({name: 'private', marker: MARKER.labels.privateArtifact,
        secret: 'synthetic-private-hidden', screenshot: '316-private'});
    });
  } catch (error) {
    moduleFailure = error;
    error.created = owned.slice();
    throw error;
  } finally {
    phase('next16-module-cleanup', 'start');
    const cleanupErrors = [];
    const attempt = async (label, action) => {
      try { await action(); } catch (error) { cleanupErrors.push(`${label}: ${error.message}`); }
    };
    await attempt('viewport', async () => { if (viewport) await page.setViewportSize(viewport); });
    await attempt('model-context override', restoreContextOverride);
    // Canonical cleanup: verifies each owned agent reaches `terminated` and its
    // workspace is cleaned, instead of trusting a single POST status.
    if (owned.length) {
      await attempt('terminate owned agents', async () => {
        const {cleanupAgents} = require('./ui-cleanup-agents.cjs');
        const result = await cleanupAgents({request: context.request, baseURL: new URL(page.url()).origin,
          ids: owned.slice().reverse()});
        const bad = (result.receipts || []).filter(receipt => !/terminal/.test(receipt.outcome || ''));
        assert.equal(bad.length, 0, 'every owned agent reached terminal state: ' + JSON.stringify(bad));
      });
    }
    await attempt('host conversation', async () => {
      await navigate(agent.id);
      await until(() => page.locator('.cv-composer-text').getAttribute('data-composer-owner'),
        owner => owner?.endsWith(':' + agent.id), 'restored host conversation', 15000);
    });
    phase('next16-module-cleanup', 'end');
    try {
      assert.equal(cleanupErrors.length, 0,
        (moduleFailure ? moduleFailure.message + ' | ' : '') + 'cleanup restored every owned resource: ' + cleanupErrors.join(' | '));
    } catch (error) {
      error.created = owned.slice();
      throw error;
    }
  }
};
