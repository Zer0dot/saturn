// Compiled production App/controllers, isolated loopback REST/SSE; never live data.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium } = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8151/');
assert.ok(['127.0.0.1', 'localhost'].includes(base.hostname), 'loopback only');
const event = (name, data) => ({ name: `agent.${name}`, data: { type: `agent_${name}`, ...data } });
const row = (seq, role, content) => ({ seq, role, content, created_at: seq,
  from: role === 'user' ? 'user:test-user' : 'self', origin: role === 'user' ? 'user' : 'agent' });
const call = n => ({ ToolCall: { call_id: `call-${n}`, fn_name: 'read_file',
  fn_arguments: { path: 'synthetic.txt' }, task_description: `Inspect synthetic fixture ${n}` } });

async function scenario(browser, options) {
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  try {
    await context.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({ type: 'welcome', user_id: 'test-user', positions: [], users: [] }));
      socket.onMessage(() => {});
    });
    const page = await context.newPage(), errors = [];
    page.on('pageerror', error => errors.push(error.message));
    const control = async body => {
      const response = await context.request.post(new URL('/__test/control', base).href, { data: body });
      assert.equal(response.status(), 200);
    };
    const emit = events => control({ events });
    const rows = Array.from({ length: 36 }, (_, i) => row(i + 1, i % 2 ? 'assistant' : 'user',
      `Reading landmark ${i + 1}\n\n${'A stable paragraph of conversation content. '.repeat(8)}`));
    rows.push(row(37, 'assistant', [call(1)]), row(38, 'tool', [
      { ToolResponse: { call_id: 'call-1', content: 'Synthetic result' } },
    ]));
    if (options.separate) rows.push(row(39, 'user', 'A separate turn'));
    await control({ reset: true, history: { atlas: rows, juniper: [] } });
    const url = new URL(base); url.searchParams.set('ui-production', '1');
    await page.goto(url.href);
    await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().click();
    await page.locator('.cv-activity').waitFor();
    await page.evaluate(() => document.fonts.ready);
    await page.waitForFunction(() => {
      const host = document.querySelector('.cv-transcript');
      return host?.scrollTop > 0 && document.getAnimations().every(a =>
        a.effect?.getTiming().iterations === Infinity || a.playState !== 'running');
    });
    const group = page.locator('[data-entry-id="activity-history-37-tool-0"] > details');
    if (options.expanded) {
      await group.locator(':scope > summary').click();
      await group.locator(':scope > summary').focus();
    }
    if (options.reading) {
      await page.locator('.cv-transcript').evaluate(host => { host.scrollTop -= 300; });
      await page.getByRole('button', { name: /Jump to latest/ }).waitFor();
    }
    if (options.scrollRace) {
      const host = page.locator('.cv-transcript');
      const jump = page.getByRole('button', { name: /Jump to latest/ });
      const stream = page.locator('[data-entry-id="atlas-stream"]');
      await emit([event('stream_chunk', { agent_id: 'atlas', content: 'First line.' })]);
      await stream.filter({ hasText: 'First line.' }).waitFor();
      // A scroll and layout change in one task precede both scroll and resize callbacks.
      const top = await host.evaluate(node => {
        node.scrollTop -= 100;
        node.querySelector('.cv-transcript-content').style.paddingBottom = '120px';
        return node.scrollTop;
      });
      await jump.waitFor();
      await emit([event('stream_chunk', { agent_id: 'atlas', content: '\n\nSecond line.' })]);
      await stream.filter({ hasText: 'Second line.' }).waitFor();
      assert.equal(await host.evaluate(node => node.scrollTop), top);
      await host.focus();
      await page.keyboard.press('End');
      await jump.waitFor({ state: 'hidden' });
      await host.evaluate(node => {
        node.addEventListener('scrollend', () => { window.pageUpFinished = true; }, { once: true });
      });
      await page.keyboard.press('PageUp');
      await page.waitForFunction(() => window.pageUpFinished);
      await jump.waitFor();
      await jump.click();
      await jump.waitFor({ state: 'hidden' });
      assert.ok(await host.evaluate(node => node.scrollHeight - node.clientHeight - node.scrollTop <= 1));
      assert.deepEqual(errors, []);
      console.log(`${options.name}: PASS`);
      return;
    }
    if (options.heldProse) {
      await emit([event('stream_chunk', { agent_id: 'atlas', content: 'Previous reply waiting for history.' })]);
      await page.locator('[data-entry-id="atlas-stream"]').filter({ hasText: 'Previous reply waiting for history.' }).waitFor();
      await emit([event('stream_end', { agent_id: 'atlas' })]);
    }
    await page.evaluate(() => {
      window.activityTrace = []; window.activityStage = 'before'; window.activityRecording = true;
      const ids = new WeakMap(); let next = 0;
      const uid = element => {
        if (!ids.has(element)) ids.set(element, ++next);
        return ids.get(element);
      };
      const sample = time => {
        if (!window.activityRecording) return;
        const host = document.querySelector('.cv-transcript');
        const landmark = host.querySelector('[data-entry-id="history-36"]');
        const entries = [...host.querySelectorAll('[data-entry-id]')].map(element => ({
          id: element.dataset.entryId, uid: uid(element),
          details: [...element.querySelectorAll('details')].map(detail => ({
            uid: uid(detail), open: detail.open,
            focused: detail.querySelector(':scope > summary') === document.activeElement,
          })),
        }));
        window.activityTrace.push({ time, stage: window.activityStage, top: host.scrollTop,
          height: host.scrollHeight, landmark: landmark.getBoundingClientRect().top, entries });
        requestAnimationFrame(sample);
      };
      requestAnimationFrame(sample);
    });
    const stage = value => page.evaluate(value => { window.activityStage = value; }, value);
    const settle = name => page.waitForFunction(name => {
      const frames = window.activityTrace.filter(frame => frame.stage === name);
      if (frames.length < 8) return false;
      const tail = frames.slice(-4);
      return tail.every(frame => frame.top === tail[0].top && frame.height === tail[0].height
        && frame.landmark === tail[0].landmark)
        && document.getAnimations().every(a => a.effect?.getTiming().iterations === Infinity || a.playState !== 'running');
    }, name);
    await settle('before');
    await stage('unrelated');
    await emit([event('reasoning_chunk', { agent_id: 'juniper', content: 'Not this conversation' })]);
    await settle('unrelated');
    await stage('reasoning');
    await emit([
      ...(options.emptyStream ? [event('stream_chunk', { agent_id: 'atlas', content: '' })] : []),
      event('reasoning_chunk', { agent_id: 'atlas', content: 'I should inspect the next file.' }),
    ]);
    const reasoning = page.locator('[aria-label="Reasoning"]').filter({ hasText: 'I should inspect' });
    await reasoning.waitFor({ state: 'attached' });
    await settle('reasoning');
    if (options.expanded) {
      await reasoning.evaluate(element => { element.closest('details').open = true; });
      await reasoning.waitFor({ state: 'visible' });
    }
    if (options.text) {
      await stage('text');
      await emit([event('stream_chunk', { agent_id: 'atlas', content: 'A real streamed reply.' })]);
      await page.locator('[data-entry-id="atlas-stream"]').filter({ hasText: 'A real streamed reply.' }).waitFor();
      await settle('text');
    }
    await stage('ended');
    await emit([event('stream_end', { agent_id: 'atlas' })]);
    await reasoning.waitFor({ state: 'detached' });
    await settle('ended');
    await stage('canonical');
    await emit([
      ...(options.heldProse ? [event('history_updated', { agent_id: 'atlas', entry: row(39, 'assistant', 'Previous reply waiting for history.') })] : []),
      event('history_updated', { agent_id: 'atlas', entry: row(options.separate || options.heldProse ? 40 : 39, 'assistant', [
      { ReasoningContent: 'I should inspect the next file.' },
      ...(options.text ? [{ Text: 'A real streamed reply.' }] : []), call(2),
    ]) })]);
    await page.waitForFunction(() => document.querySelectorAll('.cv-activity-event').length >= 2);
    await settle('canonical');
    const trace = await page.evaluate(() => { window.activityRecording = false; return window.activityTrace; });
    if (process.env.UI_ACTIVITY_TRACE) fs.writeFileSync(`${process.env.UI_ACTIVITY_TRACE}-${options.name}.json`, JSON.stringify(trace));
    const before = trace.find(frame => frame.stage === 'before');
    const old = before.entries.find(entry => entry.id === 'activity-history-37-tool-0');
    for (const frame of trace) {
      const current = frame.entries.find(entry => entry.id === old.id);
      assert.equal(current?.uid, old.uid, `${options.name}: original entry survived`);
      assert.equal(current.details[0].uid, old.details[0].uid, `${options.name}: native group survived`);
      assert.equal(current.details[0].open, !!options.expanded, `${options.name}: expansion survived`);
      if (options.expanded) assert.ok(current.details[0].focused, `${options.name}: summary focus survived`);
      if (frame.stage === 'unrelated') assert.deepEqual(frame.entries, before.entries, 'other agent is isolated');
      if (!options.separate && !options.heldProse) assert.ok(!frame.entries.some(entry => entry.id === 'stream-reasoning-atlas'), 'no phantom sibling activity');
      if (options.reading) assert.equal(frame.landmark, before.landmark, `${options.name}: reader anchor`);
      if (!options.expanded && !options.separate && !options.text && !options.heldProse) {
        assert.equal(frame.top, before.top, `${options.name}: no transient follow jump`);
        assert.equal(frame.height, before.height, `${options.name}: no transient extra row`);
      }
    }
    if (options.separate) {
      const reasoningFrame = trace.filter(frame => frame.stage === 'reasoning').at(-1);
      assert.ok(reasoningFrame.entries.some(entry => entry.id === 'stream-reasoning-atlas'), 'new turn remains separate');
      assert.ok(reasoningFrame.entries.findIndex(entry => entry.id === 'history-39')
        < reasoningFrame.entries.findIndex(entry => entry.id === 'stream-reasoning-atlas'), 'reasoning follows user even with an empty text stream');
    }
    if (options.heldProse) {
      const pending = trace.filter(frame => frame.stage === 'reasoning').at(-1);
      assert.ok(pending.entries.findIndex(entry => entry.id === 'atlas-stream') >= 0, 'previous prose still visible during handoff');
      assert.ok(pending.entries.findIndex(entry => entry.id === 'atlas-stream')
        < pending.entries.findIndex(entry => entry.id === 'stream-reasoning-atlas'), 'new reasoning never crosses held prose');
    }
    if (options.text) {
      const text = trace.filter(frame => frame.stage === 'text').at(-1);
      assert.ok(text.entries.findIndex(entry => entry.id === old.id)
        < text.entries.findIndex(entry => entry.id === 'atlas-stream'), 'reasoning/tools precede streamed prose');
      const ended = trace.filter(frame => frame.stage === 'ended').at(-1);
      assert.ok(ended.entries.some(entry => entry.id === 'atlas-stream'), 'existing prose handoff stays intact');
    }
    assert.deepEqual(errors, []);
    console.log(`${options.name}: PASS (${trace.length} continuous frames)`);
  } finally { await context.close(); }
}
(async () => {
  const browser = await chromium.launch({ headless: true });
  try {
    for (const options of [
      { name: 'stream-scroll-race', scrollRace: true },
      { name: 'following' }, { name: 'empty-text-stream', emptyStream: true },
      { name: 'expanded', expanded: true }, { name: 'text-stream', text: true },
      { name: 'reading', reading: true },
      { name: 'expanded-reading', expanded: true, reading: true },
      { name: 'separate-turn', separate: true, emptyStream: true },
      { name: 'held-prose', heldProse: true },
    ]) await scenario(browser, options);
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
