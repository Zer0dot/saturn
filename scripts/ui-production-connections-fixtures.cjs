// Response-fixture proof of UI/controllers, not external GitHub or grant success.
const assert = require('node:assert/strict');

async function runConnectionsFixtures({ page, isolated }) {
  assert.equal(isolated, true, 'disposable browser required');
  let status = { connected: true, provisioned: true, source: 'manifest', account_login: 'synthetic-org', bot_login: 'synthetic[bot]', repository_selection: 'selected', auth_mode: 'app', pat_configured: true, pat_login: 'synthetic-user' };
  let pool = { selection_active: false, repositories: [{ id: 1, full_name: 'synthetic/one', in_pool: true }, { id: 2, full_name: 'synthetic/two', in_pool: true }] };
  let grants = [
    { agent_id: 'synthetic-agent-one', agent_title: 'Synthetic first', host: 'nas.synthetic', ip: '192.168.1.2', granted_at: 1700000000 },
    { agent_id: 'synthetic-agent-one', agent_title: 'Synthetic first', host: 'nas.synthetic', ip: '192.168.1.3', granted_at: 1700000000 },
    { agent_id: 'synthetic-agent-two', agent_title: 'Synthetic second', host: 'nas.synthetic', ip: '192.168.1.4', granted_at: 1700000000 }
  ];
  const writes = [];
  const match = '**/api/v1/**';
  const route = async route => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname.replace('/api/v1', '');
    const method = request.method();
    const reply = (value, code = 200) => route.fulfill({ status: code, contentType: 'application/json', body: JSON.stringify(value) });
    if (path === '/auth/github/status') return reply(status);
    if (path === '/auth/github/repositories') return reply(pool);
    if (path === '/host-grants') return reply(grants);
    if (method === 'GET') return route.fallback();
    if (path === '/auth/github/pat') { writes.push({ path, method }); return reply({ error: 'synthetic rejection' }, 422); }
    if (path === '/auth/github/mode') { writes.push({ path, method, body: request.postDataJSON() }); status.auth_mode = request.postDataJSON().mode; return reply({}); }
    if (path === '/auth/github/pool') {
      const body = request.postDataJSON(); writes.push({ path, method, body });
      pool = { ...pool, selection_active: body.repo_ids.length > 0, repositories: pool.repositories.map(repo => ({ ...repo, in_pool: body.repo_ids.length === 0 || body.repo_ids.includes(repo.id) })) };
      return reply({});
    }
    if (path.includes('/host-grants')) {
      writes.push({ path, method, host: url.searchParams.get('host') });
      assert.equal(method, 'DELETE');
      const agent = path.split('/')[2];
      grants = grants.filter(grant => grant.agent_id !== agent || grant.host !== url.searchParams.get('host'));
      return reply({});
    }
    if (path.startsWith('/auth/github/')) throw new Error(`Unexpected synthetic GitHub write ${method} ${path}`);
    return route.fallback();
  };
  await page.route(match, route);
  const settings = page.getByRole('dialog', { name: 'Settings', exact: true });
  if (!await settings.isVisible()) await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
  await settings.getByRole('button', { name: 'Connections', exact: true }).click();
  const view = settings.getByTestId('settings-connections');
  const refresh = async text => {
    await view.getByRole('button', { name: 'Refresh connections', exact: true }).click();
    await view.getByText(text, { exact: false }).waitFor();
  };
  const settle = async () => {
    await view.getByRole('combobox', { name: 'Active GitHub source', exact: true }).waitFor({ state: 'visible' });
    const end = Date.now() + 10000;
    while (!await view.getByRole('combobox', { name: 'Active GitHub source', exact: true }).isEnabled()) {
      assert.ok(Date.now() < end, 'canonical refresh settled');
      await page.waitForTimeout(25);
    }
  };
  try {
    await refresh('Connected to synthetic-org');
    assert.equal(await view.getByRole('button', { name: 'Uninstall installation from GitHub…', exact: true }).count(), 1);
    const pat = view.getByLabel('New personal access token', { exact: true });
    await pat.fill('synthetic-invalid-replacement');
    await view.getByRole('button', { name: 'Validate and apply PAT', exact: true }).click();
    await view.getByText(/Request failed or its outcome is uncertain/).waitFor();
    assert.equal(await pat.inputValue(), 'synthetic-invalid-replacement');
    assert.ok((await view.textContent()).includes('synthetic-user'), 'last-known credential identity retained');
    await view.getByRole('button', { name: 'Cancel PAT replacement', exact: true }).click();
    assert.equal(await pat.inputValue(), '');
    assert.equal(writes.filter(write => write.path === '/auth/github/pat').length, 1);

    await view.getByRole('combobox', { name: 'Active GitHub source', exact: true }).selectOption('pat');
    await settle();
    assert.deepEqual(writes.find(write => write.path === '/auth/github/mode').body, { mode: 'pat' });
    assert.equal(status.pat_configured, true);
    assert.equal(status.provisioned, true, 'source switch preserves App registration');
    await view.getByRole('combobox', { name: 'Active GitHub source', exact: true }).selectOption('app');
    await settle();

    await view.getByRole('button', { name: 'Load installed repositories', exact: true }).click();
    const one = view.getByLabel('synthetic/one', { exact: true });
    const two = view.getByLabel('synthetic/two', { exact: true });
    await one.waitFor();
    await two.uncheck();
    await view.getByRole('button', { name: 'Apply repository pool', exact: true }).click();
    await settle();
    assert.deepEqual(writes.find(write => write.path === '/auth/github/pool').body, { repo_ids: [1] });
    assert.equal(await two.isChecked(), false);
    await one.uncheck();
    assert.equal(await view.getByRole('button', { name: 'Apply repository pool', exact: true }).isEnabled(), false);
    page.once('dialog', dialog => dialog.accept());
    await view.getByRole('button', { name: 'Use all installed repositories…', exact: true }).click();
    await settle();
    assert.deepEqual(writes.filter(write => write.path === '/auth/github/pool').at(-1).body, { repo_ids: [] });
    assert.equal(await one.isChecked(), true);
    assert.equal(await two.isChecked(), true);

    // Editing a pool then observing external canonical drift must not overwrite it.
    await two.uncheck();
    pool = { ...pool, selection_active: true, repositories: pool.repositories.map(repo => ({ ...repo, in_pool: repo.id === 2 })) };
    await view.getByRole('button', { name: 'Load installed repositories', exact: true }).click();
    await settle();
    assert.equal(await one.isChecked(), true);
    assert.equal(await two.isChecked(), false);
    const beforePool = writes.filter(write => write.path === '/auth/github/pool').length;
    await view.getByRole('button', { name: 'Apply repository pool', exact: true }).click();
    await view.getByText('Repository pool changed since this draft. Reload before applying; draft retained.', { exact: true }).waitFor();
    assert.equal(writes.filter(write => write.path === '/auth/github/pool').length, beforePool, 'conflict prevented mutation');
    await view.getByRole('button', { name: 'Discard pool changes', exact: true }).click();
    assert.equal(await one.isChecked(), false);
    assert.equal(await two.isChecked(), true);

    const hostRows = view.locator('.connection-grant');
    assert.equal(await hostRows.count(), 2, 'two pinned IPs grouped within one agent/host');
    const first = hostRows.filter({ hasText: 'Synthetic first' });
    assert.ok((await first.textContent()).includes('192.168.1.2, 192.168.1.3'));
    page.once('dialog', dialog => dialog.accept());
    await first.getByRole('button', { name: "Revoke agent's host access…", exact: true }).click();
    await first.waitFor({ state: 'hidden' });
    assert.equal(await hostRows.count(), 1);
    assert.equal(writes.find(write => write.path.includes('/host-grants')).path, '/agents/synthetic-agent-one/host-grants');
    assert.equal(grants[0].agent_id, 'synthetic-agent-two');

    status = { ...status, connected: false, key_error: true, source: 'config' };
    await refresh('deployment-managed registration must be repaired by the operator');
    assert.equal(await view.getByRole('button', { name: 'Forget local App registration…', exact: true }).count(), 0);
    status = { ...status, source: 'manifest' };
    await refresh('Stored App key cannot be decrypted. Forget the local registration');
    assert.equal(await view.getByRole('button', { name: 'Forget local App registration…', exact: true }).count(), 1);
    assert.equal(writes.some(write => /disconnect|deprovision/.test(write.path)), false, 'no external consent/destructive operation attempted');
    return { kind: 'response-fixture-only', checks: ['PAT failure retains replacement and existing identity', 'source switch preserves both configurations', 'pool subset/all', 'pool conflict retains draft', 'agent-local grouped-host revoke projection', 'deployment-managed recovery guard'], limitations: ['No real GitHub success, installation, PAT validation, consent or real host grant revoked'] };
  } finally {
    await page.unroute(match, route);
  }
}
module.exports = { runConnectionsFixtures };
