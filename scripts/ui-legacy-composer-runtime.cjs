const assert = require('node:assert/strict');
const {randomUUID} = require('node:crypto');
const {withResponse} = require('./ui-observe-response.cjs');
const {cleanupAgents} = require('./ui-cleanup-agents.cjs');

// Real legacy editor, uploads, callback and dispatch; keyboard composition is synthetic.
module.exports.runLegacyComposer = async ({context, api, check, until, baseURL, awaitProcessed}) => {
  const owned = [], failures = [], posts = [], uploads = [], errors = [];
  let page, priorPaused, completed = 0, sent;
  const suffix = randomUUID().slice(0, 8);
  const frame = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const runCase = async (label, action) => {
    let invoked = 0;
    await check(label, async () => {
      assert.equal(++invoked, 1);
      try { await action(); completed++; }
      catch (error) { failures.push(error); throw error; }
    });
    assert.equal(invoked, 1, 'child callback must execute');
  };
  const cleanup = async action => { try { await action(); } catch (error) { failures.push(error); } };
  try {
    priorPaused = (await api('GET', 'dispatcher/status')).paused;
    assert.equal(typeof priorPaused, 'boolean');
    await api('POST', 'dispatcher/pause');
    const agent = await api('POST', 'agents', {title: 'Legacy composer ' + suffix});
    owned.push(agent.id);
    page = await context.newPage();
    page.on('pageerror', error => errors.push(error));
    page.on('request', request => {
      const pathname = new URL(request.url()).pathname;
      if (request.method() !== 'POST') return;
      if (pathname === '/api/v1/files') uploads.push(request);
      if (pathname === `/api/v1/agents/${agent.id}/inbox` || pathname === `/api/v1/agents/${agent.id}/priority`) posts.push(request);
    });
    await page.goto(new URL('/', baseURL).href);
    await page.getByTitle('Settings', {exact: true}).waitFor();
    assert.equal(await page.locator('[data-production-ui]').count(), 0);
    const editor = id => page.locator(`[id="textarea-${id}"]`);
    const select = async row => {
      await page.getByTitle('Settings', {exact: true}).press('Control+e');
      const search = page.getByPlaceholder('Search agents...', {exact: true});
      await search.waitFor();
      await search.fill(row.title); await search.press('Enter');
      await editor(row.id).waitFor();
    };
    await select(agent);
    await runCase('legacy composer composing Enter preserves drafts and plain Enter sends once', async () => {
      const input = editor(agent.id), text = 'UI lifecycle Synthetic composition ' + suffix;
      await input.fill(text);
      const key = extra => input.evaluate((node, extra) => node.dispatchEvent(new KeyboardEvent('keydown', {
        key: 'Enter', code: 'Enter', bubbles: true, cancelable: true, ...extra,
      })), extra);
      assert.equal(await key({isComposing: true}), true, 'composition confirmation remains native');
      await frame();
      assert.equal(await input.inputValue(), text);
      assert.equal(posts.length, 0);
      await input.press('Shift+Enter'); await input.press('x');
      assert.equal(await input.inputValue(), text + '\nx', 'Shift Enter remains a newline');
      assert.equal(posts.length, 0);
      const response = await withResponse(page, response => response.request().method() === 'POST' &&
        new URL(response.url()).pathname === `/api/v1/agents/${agent.id}/priority`, () => input.press('Enter'));
      assert(response.ok()); sent = await response.json(); assert(sent.id);
      await until(() => input.inputValue(), value => value === '', 'ordinary Enter clears sent draft');
      assert.equal(posts.length, 1);
      assert.equal(posts[0].postDataJSON().payload, text + '\nx');
      const stored = await api('GET', `agents/${agent.id}/inbox`);
      assert.equal(stored.filter(row => row.id === sent.id).length, 1);
    });
    await runCase('legacy composer file handlers remain single and owned across takeover and remount', async () => {
      await api('POST', 'dispatcher/resume');
      await awaitProcessed(sent.id);
      let detached = await editor(agent.id).elementHandle();
      const question = await api('POST', `agents/${agent.id}/inbox`, {payload: 'UI lifecycle ordinary callback.'});
      await awaitProcessed(question.id);
      const later = page.getByRole('button', {name: 'ANSWER LATER', exact: true});
      await later.waitFor();
      await api('POST', 'dispatcher/pause');
      const emitFile = async (handle, kind, name) => handle.evaluate((node, {kind, name}) => {
        const data = new DataTransfer();
        data.items.add(new File(['legacy composer attachment'], name, {type: 'text/plain'}));
        const event = kind === 'paste'
          ? new ClipboardEvent('paste', {clipboardData: data, bubbles: true, cancelable: true})
          : new DragEvent('drop', {dataTransfer: data, bubbles: true, cancelable: true});
        node.dispatchEvent(event);
        return event.defaultPrevented;
      }, {kind, name});
      const rejectDetached = async handle => {
        const before = uploads.length;
        assert.equal(await handle.evaluate(node => node.isConnected), false);
        assert.equal(await emitFile(handle, 'paste', 'detached-' + suffix + '.txt'), false);
        assert.equal(await emitFile(handle, 'drop', 'detached-drop-' + suffix + '.txt'), false);
        await frame(); assert.equal(uploads.length, before, 'detached editor cannot ingest');
        await handle.dispose();
      };
      await rejectDetached(detached);
      await later.click(); await editor(agent.id).waitFor();
      let markers = 0;
      const attach = async (row, kind) => {
        const before = uploads.length;
        const markerCount = ((await editor(row.id).inputValue()).match(/\[attachment:\d+\]/g) || []).length;
        const handle = await editor(row.id).elementHandle();
        const response = await withResponse(page, response => response.request().method() === 'POST' &&
          new URL(response.url()).pathname === '/api/v1/files', async () => {
            assert.equal(await emitFile(handle, kind, `${suffix}-${kind}-${before}.txt`), true, 'mounted file ingestion prevents native default');
          });
        await handle.dispose(); assert(response.ok());
        await frame(); assert.equal(uploads.length, before + 1, 'one ingestion/upload per event');
        return until(() => editor(row.id).inputValue(), value =>
          (value.match(/\[attachment:\d+\]/g) || []).length === markerCount + 1, 'one admitted attachment marker');
      };
      for (let round = 0; round < 3; round++) {
        if (round) {
          const prior = await editor(agent.id).inputValue();
          detached = await editor(agent.id).elementHandle();
          await page.getByTitle("Answer the agent's pending question", {exact: true}).click();
          await later.waitFor(); await rejectDetached(detached);
          if (round === 1) await later.click();
          else await page.getByTitle('Minimize — answer later', {exact: true}).click();
          await editor(agent.id).waitFor();
          assert.equal(await editor(agent.id).inputValue(), prior, 'takeover preserves attachment draft');
        }
        for (const kind of ['paste', 'drop']) {
          const value = await attach(agent, kind);
          assert.equal((value.match(/\[attachment:\d+\]/g) || []).length, ++markers);
        }
      }
      const original = await editor(agent.id).inputValue();
      const other = await api('POST', 'agents', {title: 'Other composer ' + suffix}); owned.push(other.id);
      await select(other);
      assert.equal(await editor(other.id).inputValue(), '');
      const otherValue = await attach(other, 'paste');
      assert.equal((otherValue.match(/\[attachment:\d+\]/g) || []).length, 1);
      detached = await editor(other.id).elementHandle();
      await select(agent); await rejectDetached(detached);
      assert.equal(await editor(agent.id).inputValue(), original, 'foreign editor does not change original draft');
      const drawerState = () => editor(agent.id).evaluate(node => {
        const drawer = node.closest('[style*="translateX"]');
        if (!drawer) throw new Error('editor has no sliding drawer');
        const style = getComputedStyle(drawer);
        return {connected: node.isConnected, pointerEvents: style.pointerEvents,
          translated: new DOMMatrixReadOnly(style.transform).m41, width: drawer.getBoundingClientRect().width};
      });
      await editor(agent.id).press('Escape');
      await until(drawerState, state => state.connected && state.pointerEvents === 'none' &&
        state.translated >= state.width - 1, 'Escape closes the mounted drawer');
      assert.equal(await editor(agent.id).inputValue(), original, 'closed drawer preserves original draft');
      await select(agent);
      await until(drawerState, state => state.pointerEvents === 'auto' && Math.abs(state.translated) < 1,
        'selected drawer reopens');
      assert.equal(await editor(agent.id).inputValue(), original, 'panel reopen preserves original draft');
      const value = await attach(agent, 'drop');
      assert.equal((value.match(/\[attachment:\d+\]/g) || []).length, markers + 1);
    });
  } finally {
    if (owned.length) await cleanup(async () => {
      const result = await cleanupAgents({request: context.request, baseURL, ids: owned});
      assert.deepEqual(result.failures, []);
      assert.equal(result.receipts.length, owned.length);
    });
    if (typeof priorPaused === 'boolean') await cleanup(async () => {
      await api('POST', priorPaused ? 'dispatcher/pause' : 'dispatcher/resume');
      assert.equal((await api('GET', 'dispatcher/status')).paused, priorPaused);
    });
    if (page) await cleanup(() => page.close());
  }
  assert.equal(completed, 2, 'both substantive composer cases completed');
  assert.deepEqual(errors, []);
  if (failures.length) throw new AggregateError(failures, 'legacy composer or cleanup failed');
};
