const assert = require('node:assert/strict');
const {randomUUID} = require('node:crypto');
const {withResponse} = require('./ui-observe-response.cjs');
const {holdRealResponse} = require('./ui-held-response.cjs');
const {cleanupAgents} = require('./ui-cleanup-agents.cjs');

module.exports.runLegacySettings = async ({context, api, check, until, baseURL}) => {
  const failures = [], completed = new Set(), agents = [], integrations = [], routes = new Set();
  const errors = [], promptWrites = [], promptReads = [];
  const base = new URL('/', baseURL).href;
  const suffix = randomUUID().replaceAll('-', '').slice(0, 12);
  const promptPath = '/api/v1/settings/system-prompt';
  const promptPattern = '**' + promptPath;
  let page, agent, priorPrompt, priorPaused, promptTouched = false, dispatcherTouched = false;
  const record = (label, error) => failures.push(new Error(`${label}: ${error.message}`, {cause: error}));
  const attempt = async (label, action) => {
    try { await action(); } catch (error) { record(label, error); }
  };
  const runCase = async (label, action) => {
    let invoked = 0, recorded = false;
    try {
      await check(label, async () => {
        try {
          assert.equal(++invoked, 1, 'child callback invoked more than once');
          await action();
          completed.add(label);
        } catch (error) {
          recorded = true;
          record(label, error);
          throw error;
        }
      });
    } catch (error) {
      if (!recorded) record(label, error);
    }
    if (!invoked) record(label, new Error('child callback was not executed'));
  };
  const dispose = async handle => {
    try { await handle(); } finally { routes.delete(handle); }
  };
  const setPrompt = async value => {
    promptTouched = true;
    await api('PUT', 'settings/system-prompt', {value});
    assert.equal((await api('GET', 'settings/system-prompt')).value, value);
  };
  const trackIntegration = row => {
    assert.equal(typeof row.id, 'string', 'created integration ID missing');
    assert(row.id.length, 'created integration ID empty');
    integrations.push(row.id);
    return row;
  };
  const requestMatches = (method, pathname) => response =>
    response.request().method() === method && new URL(response.url()).pathname === pathname;
  const observeRequest = request => {
    const pathname = new URL(request.url()).pathname;
    if (pathname === promptPath && request.method() === 'PUT') promptWrites.push(request.postDataJSON());
    if (pathname === promptPath && request.method() === 'GET') promptReads.push(pathname);
  };
  const observeError = error => errors.push(error);

  try {
    const prompt = await api('GET', 'settings/system-prompt');
    priorPrompt = prompt.value ?? '';
    assert.equal(typeof priorPrompt, 'string');
    priorPaused = (await api('GET', 'dispatcher/status')).paused;
    assert.equal(typeof priorPaused, 'boolean');
    dispatcherTouched = true;
    await api('POST', 'dispatcher/pause');
    assert.equal((await api('GET', 'dispatcher/status')).paused, true);
    page = await context.newPage();
    page.on('request', observeRequest);
    page.on('pageerror', observeError);

    const section = () => page.getByRole('heading', {name: 'System Prompt Addendum', exact: true}).locator('..');
    const editor = () => section().locator('textarea');
    const savePrompt = () => section().getByRole('button', {name: 'Save', exact: true});
    const navigate = async () => {
      await page.goto(base);
      await page.getByTitle('Settings', {exact: true}).waitFor();
      assert.equal(await page.locator('[data-production-ui]').count(), 0, 'legacy root required');
    };
    const openSettings = async () => {
      await page.getByTitle('Settings', {exact: true}).click();
      await section().waitFor();
    };
    const frame = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    const blockedInput = async () => {
      assert.equal(await editor().isDisabled(), true);
      assert.equal(await savePrompt().isDisabled(), true);
      await editor().evaluate(node => {
        node.value = 'Forbidden unhydrated replacement';
        node.dispatchEvent(new Event('input', {bubbles: true}));
      });
      await savePrompt().evaluate(node => node.dispatchEvent(new MouseEvent('click', {bubbles: true})));
      await frame();
    };
    const persistPrompt = async value => {
      await editor().fill(value);
      const response = await withResponse(page, requestMatches('PUT', promptPath), () => savePrompt().click());
      assert(response.ok(), 'instruction save failed');
      assert.deepEqual(response.request().postDataJSON(), {value});
      await until(() => section().count(), count => count === 0, 'instruction save closed settings');
      assert.equal((await api('GET', 'settings/system-prompt')).value, value);
    };

    await runCase('legacy settings held hydration preserves admitted edits', async () => {
      const stored = 'Legacy stored instructions ' + suffix;
      const admitted = 'Legacy admitted edit ' + suffix;
      await setPrompt(stored);
      await navigate();
      const writeCount = promptWrites.length, readCount = promptReads.length;
      const held = await holdRealResponse(page, promptPattern, request => request.method() === 'GET');
      const release = () => held.release();
      routes.add(release);
      try {
        await openSettings();
        await until(held.captured, value => value, 'real hydration GET captured');
        await blockedInput();
        assert.equal(promptWrites.length, writeCount, 'deferred hydration emitted a placeholder PUT');
        assert.equal((await api('GET', 'settings/system-prompt')).value, stored);
      } finally {
        await attempt('release held hydration route', () => dispose(release));
      }
      await until(() => editor().inputValue(), value => value === stored, 'stored instructions hydrated');
      assert.equal(await editor().isDisabled(), false);
      await editor().fill(admitted);
      await frame();
      assert.equal(await editor().inputValue(), admitted);
      assert.equal(promptReads.length - readCount, 1, 'admitted input restarted hydration');
      await persistPrompt(admitted);
      assert.deepEqual(promptWrites.slice(writeCount), [{value: admitted}]);
    });

    await runCase('legacy settings aborted hydration fails closed (transport fixture only)', async () => {
      const stored = 'Legacy failed-hydration instructions ' + suffix;
      await setPrompt(stored);
      await navigate();
      const writeCount = promptWrites.length, active = new Set(), routeErrors = [];
      let aborted = 0;
      const handler = route => {
        const task = (async () => {
          if (route.request().method() === 'GET') {
            aborted++;
            await route.abort('failed');
          } else { await route.continue(); }
        })().catch(error => routeErrors.push(error));
        active.add(task);
        task.then(() => active.delete(task));
        return task;
      };
      await page.route(promptPattern, handler);
      const drain = async () => {
        while (active.size) await Promise.all([...active]);
        try { await page.unroute(promptPattern, handler); }
        catch (error) { routeErrors.push(error); }
        if (routeErrors.length) throw new AggregateError(routeErrors,
          'aborted hydration transport failed: ' + routeErrors.map(error => error.message).join('; '));
      };
      routes.add(drain);
      try {
        await openSettings();
        await section().getByText('Instructions could not load. Close and reopen settings to retry before editing.', {exact: true}).waitFor();
        assert.equal(aborted, 1, 'expected exactly one aborted hydration GET');
        await blockedInput();
        assert.equal(promptWrites.length, writeCount, 'failed hydration emitted a placeholder PUT');
        assert.equal((await api('GET', 'settings/system-prompt')).value, stored);
      } finally {
        await attempt('drain aborted hydration route', () => dispose(drain));
      }
    });

    await runCase('legacy settings hydrated instructions can be intentionally cleared', async () => {
      const stored = 'Legacy instructions before clear ' + suffix;
      await setPrompt(stored);
      await navigate();
      await openSettings();
      await until(() => editor().inputValue(), value => value === stored, 'clear draft hydrated');
      assert.equal(await editor().isDisabled(), false);
      const writeCount = promptWrites.length;
      await persistPrompt('');
      assert.deepEqual(promptWrites.slice(writeCount), [{value: ''}]);
    });

    const selectAgent = async () => {
      assert(agent, 'owned agent setup unavailable');
      await navigate();
      await page.keyboard.press('Control+e');
      const search = page.getByPlaceholder('Search agents...', {exact: true});
      await search.waitFor();
      await search.fill(agent.title);
      await search.press('Enter');
      await page.getByRole('button', {name: 'LOADOUT', exact: true}).click();
    };
    const httpSection = () => page.locator('div.mb-4').filter({has: page.getByText('HTTP', {exact: true})});
    const modal = name => page.getByRole('heading', {name, exact: true}).locator('..').locator('..');
    const credentialLimitation = async form => {
      assert.equal(await form.locator('input[type=password]').count(), 0);
      await form.getByText('This form cannot store credentials. Ask an agent to set up or rotate authenticated integrations.', {exact: true}).waitFor();
    };
    const assertDetail = (row, id, expected, status = 'missing') => {
      assert.equal(row.id, id);
      assert.equal(row.agent_id, agent.id);
      assert.equal(row.kind, 'http');
      assert.equal(row.name, expected.name);
      for (const key of ['url', 'method', 'headers', 'body_schema', 'auth_kind', 'tool_name', 'tool_description'])
        assert.deepEqual(row.config[key], expected[key], 'canonical HTTP detail ' + key);
      assert.equal(row.config.credential_status, status);
    };
    await attempt('owned agent setup', async () => {
      const row = await api('POST', 'agents', {title: 'Legacy settings fixture ' + suffix});
      assert.equal(typeof row.id, 'string');
      assert(row.id.length);
      agents.push(row.id);
      agent = row;
    });

    await runCase('legacy settings tokenless bearer create persists canonical detail', async () => {
      await selectAgent();
      const manual = page.getByRole('button', {name: 'Add HTTP integration manually', exact: true});
      await until(() => manual.isVisible(), value => value, 'empty owned integration list');
      await manual.click();
      const form = modal('Add HTTP integration');
      await form.waitFor();
      const expected = {
        kind: 'http', name: 'legacy_tokenless_' + suffix,
        url: 'https://example.com/legacy-tokenless', method: 'PATCH',
        headers: {'X-Legacy': 'create'}, body_schema: {type: 'object', properties: {message: {type: 'string'}}},
        auth_kind: 'bearer', tool_name: 'legacy_tokenless_' + suffix,
        tool_description: 'Legacy tokenless fixture',
      };
      await form.getByPlaceholder('post_thing', {exact: true}).fill(expected.name);
      await form.getByPlaceholder('https://example.com/api', {exact: true}).fill(expected.url);
      await form.locator('select').nth(0).selectOption(expected.method);
      await form.locator('select').nth(1).selectOption(expected.auth_kind);
      await form.getByRole('button', {name: '+ Add', exact: true}).click();
      await form.getByPlaceholder('Header-Name', {exact: true}).fill('X-Legacy');
      await form.getByPlaceholder('value', {exact: true}).fill('create');
      await form.locator('textarea').nth(0).fill(JSON.stringify(expected.body_schema));
      await form.getByPlaceholder('Description shown to the agent in its tool list', {exact: true}).fill(expected.tool_description);
      await credentialLimitation(form);
      const response = await withResponse(page, requestMatches('POST', `/api/v1/agents/${agent.id}/integrations`),
        () => form.getByRole('button', {name: 'Create', exact: true}).click());
      try {
        assert(response.ok(), 'tokenless create failed');
      } catch (error) {
        if (error instanceof assert.AssertionError && error.actual === false) {
          let status = 'UNAVAILABLE', body = 'UNAVAILABLE';
          try { status = String(response.status()).slice(0, 80); } catch {}
          try {
            const encoded = JSON.stringify(await response.text());
            body = encoded.slice(0, 2048) + (encoded.length > 2048 ? ' [truncated]' : '');
          } catch {}
          try { error.message += ` (status=${status}, body=${body})`; } catch {}
        }
        throw error;
      }
      const created = trackIntegration(await response.json());
      assert.deepEqual(response.request().postDataJSON(), expected);
      const detail = await api('GET', `agents/${agent.id}/integrations/${created.id}`);
      assertDetail(detail, created.id, expected);
      await until(() => form.count(), count => count === 0, 'tokenless create closed modal');
    });

    await runCase('legacy settings HTTP edit preserves independent tool and authentication', async () => {
      assert(agent, 'owned agent setup unavailable');
      const initial = {
        kind: 'http', name: 'Legacy independent display ' + suffix,
        url: 'https://example.com/legacy-original', method: 'POST', headers: {'X-Legacy': 'original'},
        body_schema: {}, auth_kind: 'bearer', tool_name: 'legacy_independent_' + suffix,
        tool_description: 'Legacy original fixture',
      };
      const created = trackIntegration(await api('POST', `agents/${agent.id}/integrations`, initial));
      const original = await api('GET', `agents/${agent.id}/integrations/${created.id}`);
      assertDetail(original, created.id, initial);
      assert.notEqual(initial.name, initial.tool_name);
      await selectAgent();
      await httpSection().getByText(initial.name, {exact: true}).click();
      const form = modal('Edit HTTP integration');
      await form.waitFor();
      await form.getByText('bearer (fixed)', {exact: true}).waitFor();
      assert.equal(await form.locator('select').count(), 1);
      assert((await form.textContent()).includes(initial.tool_name));
      await credentialLimitation(form);
      const name = 'Legacy renamed display ' + suffix;
      const patch = {kind: 'http', url: 'https://example.com/legacy-edited', method: 'PUT',
        headers: {'X-Edited': 'changed'}, body_schema: {type: 'object', required: ['message']},
        tool_description: 'Legacy updated fixture'};
      await form.getByPlaceholder('post_thing', {exact: true}).fill(name);
      await form.getByPlaceholder('https://example.com/api', {exact: true}).fill(patch.url);
      await form.locator('select').selectOption(patch.method);
      await form.getByPlaceholder('Header-Name', {exact: true}).fill('X-Edited');
      await form.getByPlaceholder('value', {exact: true}).fill('changed');
      await form.locator('textarea').nth(0).fill(JSON.stringify(patch.body_schema));
      await form.getByPlaceholder('Description shown to the agent in its tool list', {exact: true}).fill(patch.tool_description);
      const response = await withResponse(page, requestMatches('PUT', `/api/v1/agents/${agent.id}/integrations/${created.id}`),
        () => form.getByRole('button', {name: 'Save', exact: true}).click());
      assert(response.ok(), 'HTTP edit failed');
      assert.deepEqual(response.request().postDataJSON(), {name, config_patch: patch});
      const detail = await api('GET', `agents/${agent.id}/integrations/${created.id}`);
      assertDetail(detail, created.id, {...initial, ...patch, name}, original.config.credential_status);
      for (const key of ['tool_name', 'auth_kind', 'credential_status'])
        assert.equal(detail.config[key], original.config[key], 'immutable HTTP detail ' + key);
      await until(() => form.count(), count => count === 0, 'HTTP edit closed modal');
    });
  } catch (error) {
    record('legacy settings setup', error);
  } finally {
    for (const route of routes) await attempt('drain remaining hydration route', () => dispose(route));
    if (promptTouched) await attempt('restore effective prior instructions', async () => {
      await api('PUT', 'settings/system-prompt', {value: priorPrompt});
      assert.equal((await api('GET', 'settings/system-prompt')).value ?? '', priorPrompt);
    });
    if (agent) for (const id of integrations) await attempt('remove owned integration ' + id, async () => {
      await api('DELETE', `agents/${agent.id}/integrations/${id}`);
      const remaining = await api('GET', `agents/${agent.id}/integrations`);
      assert(!remaining.some(row => row.id === id), 'owned integration still exists');
    });
    if (agents.length) await attempt('cleanup owned agents', async () => {
      const result = await cleanupAgents({request: context.request, baseURL: base, ids: agents});
      for (const failure of result.failures) record('cleanup owned agent ' + failure.id, new Error(failure.error));
      assert.equal(result.receipts.length, new Set(agents).size);
      assert(result.receipts.every(receipt => receipt.outcome), 'owned agent cleanup incomplete');
    });
    if (dispatcherTouched) await attempt('restore prior dispatcher state', async () => {
      await api('POST', priorPaused ? 'dispatcher/pause' : 'dispatcher/resume');
      assert.equal((await api('GET', 'dispatcher/status')).paused, priorPaused);
    });
    if (page) {
      page.off('request', observeRequest);
      page.off('pageerror', observeError);
      await attempt('close owned legacy page', async () => {
        await page.close();
        assert.equal(page.isClosed(), true, 'owned legacy page did not close');
      });
    }
    for (const error of errors) record('owned legacy page error', error);
  }
  if (completed.size !== 5) record('legacy settings completion', new Error(`${completed.size}/5 child callbacks succeeded`));
  if (failures.length) throw new AggregateError(failures, failures.map(error => error.message).join('\n'));
};
