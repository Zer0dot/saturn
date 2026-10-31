// Real-runtime C2 regression. Caller owns a disposable authenticated runtime/page.
const assert = require('node:assert/strict');
const { withResponse } = require('./ui-observe-response.cjs');

async function until(read, predicate, label, timeout = 15000) {
  const end = Date.now() + timeout;
  do {
    const value = await read();
    if (predicate(value)) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  } while (Date.now() < end);
  throw new Error(`Timed out: ${label}`);
}

async function restoreProvidersRuntime({request, baseURL, before, providerID, displayName}) {
  const base = new URL(baseURL), failures = [];
  const attempt = async action => {
    try { await action(); } catch (error) { failures.push(error); }
  };
  const call = async (method, path, data) => {
    const response = await request.fetch(new URL(`/api/v1${path}`, base).href, {
      method, headers: {Origin: base.origin}, ...(data === undefined ? {} : {data}),
    });
    assert.equal(response.status(), method === 'GET' ? 200 : 204, `restore ${method} ${path}`);
    return method === 'GET' ? response.json() : undefined;
  };
  const settings = [
    ['/settings/tier-models', before.tier],
    ['/settings/models/default', before.default],
    ['/settings/reasoning-effort', before.effort],
  ];
  for (const [path, value] of settings) await attempt(() => call('POST', path, value));
  await attempt(async () => {
    const owned = row => row.id === providerID || row.display_name === displayName;
    for (const row of (await call('GET', '/custom-providers')).providers.filter(owned)) {
      await call('DELETE', `/custom-providers/${encodeURIComponent(row.id)}`);
    }
    assert.equal((await call('GET', '/custom-providers')).providers.some(owned), false);
  });
  await attempt(async () => {
    if ((await call('GET', '/provider-keys')).groq) await call('DELETE', '/provider-keys/groq');
    assert.equal((await call('GET', '/provider-keys')).groq, false);
  });
  for (const provider of ['tavily', 'exa']) await attempt(async () => {
    if ((await call('GET', '/web-search')).providers[provider].removable) {
      await call('DELETE', `/web-search/keys/${provider}`);
    }
    assert.equal((await call('GET', '/web-search')).providers[provider].set, false);
  });
  for (const [path, value] of settings) await attempt(async () => {
    assert.deepEqual(await call('GET', path), value, `canonical restore ${path}`);
  });
  await attempt(async () => assert.deepEqual(await call('GET', '/web-search'), before.search));
  if (failures.length) throw new AggregateError(failures, 'provider fixture restoration failed');
}

async function runProvidersRuntime({ page, baseURL, isolated }) {
  assert.equal(isolated, true, 'disposable synthetic runtime required');
  const base = new URL(baseURL);
  assert.ok(['127.0.0.1', 'localhost'].includes(base.hostname), 'loopback test ingress only');
  const request = page.context().request;
  const read = async path => {
    const response = await request.get(new URL(`/api/v1${path}`, base).href);
    assert.equal(response.status(), 200, `canonical GET ${path}`);
    return response.json();
  };
  const suffix = `c2-${Date.now()}`;
  const secret = `synthetic-not-a-provider-key-${suffix}`;
  const modelID = `phase1-${suffix}`;
  const displayName = `Synthetic provider ${suffix}`;
  const failures = [];
  const onPageError = error => failures.push(error.message);
  page.on('pageerror', onPageError);
  const beforeTier = await read('/settings/tier-models');
  const beforeDefault = await read('/settings/models/default');
  const beforeEffort = await read('/settings/reasoning-effort');
  const beforeSearch = await read('/web-search');
  assert.equal(beforeSearch.providers.tavily.set, false, 'fixture starts without Tavily credentials');
  assert.equal(beforeSearch.providers.exa.set, false, 'fixture starts without Exa credentials');
  const beforeKeys = await read('/provider-keys');
  assert.equal(beforeKeys.groq, false, 'fixture starts without Groq credentials');
  const settings = page.getByRole('dialog', { name: 'Settings', exact: true });
  if (!await settings.isVisible()) await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
  const category = async name => {
    await settings.getByRole('button', { name, exact: true }).click();
  };
  const models = settings.locator('[data-testid="settings-providers"]');
  const connections = settings.locator('[data-testid="settings-connections"]');
  let providerID, primaryError;
  const acceptDialog = async action => {
    page.once('dialog', dialog => dialog.accept());
    await action();
  };
  try {
    const rejected = await request.post(new URL('/api/v1/settings/tier-models', base).href, {data: beforeTier});
    assert.equal(rejected.status(), 403, 'management mutation without Origin is rejected');
    assert.equal((await rejected.json()).code, 'management_origin_required');
    assert.deepEqual(await read('/settings/tier-models'), beforeTier, 'rejected request cannot mutate tiers');
    await category('Models & providers');
    await models.getByLabel('Add provider', { exact: true }).waitFor();
    await models.locator('#provider-catalog').selectOption('groq');
    const groq = models.locator('[data-provider="groq"]');
    const key = groq.getByLabel('New API key', { exact: true });
    assert.equal(await key.getAttribute('type'), 'password');
    await key.fill(secret);
    await groq.getByRole('button', { name: 'Apply key', exact: true }).click();
    await until(() => read('/provider-keys'), state => state.groq, 'Groq key saved in real runtime');
    await until(() => key.inputValue(), value => value === '', 'write-only key cleared after canonical read');
    assert.ok(!JSON.stringify(await read('/provider-keys')).includes(secret));
    assert.equal(await groq.getByRole('button', { name: 'Refresh models', exact: true }).count(), 0,
      'no unsupported built-in discovery or automatic remote test');
    await acceptDialog(() => groq.getByRole('button', { name: 'Remove stored key…', exact: true }).click());
    await until(() => read('/provider-keys'), state => !state.groq, 'stored key removed');

    await models.locator('#provider-catalog').selectOption('custom');
    await models.getByLabel('Display name', { exact: true }).fill(displayName);
    await models.getByLabel('Base URL', { exact: true }).fill('http://127.0.0.1:1/v1/');
    await models.getByLabel('API key (optional for keyless endpoints)', { exact: true }).fill(secret);
    await models.getByRole('button', { name: 'Check connection / discover models', exact: true }).click();
    await models.getByText(/Connection\/model-list check failed/).waitFor();
    assert.equal(await models.getByLabel('Display name', { exact: true }).inputValue(), displayName);
    assert.equal(await models.getByLabel('API key (optional for keyless endpoints)', { exact: true }).inputValue(), secret);
    assert.ok(!JSON.stringify(await read('/custom-providers')).includes(secret));
    await models.getByLabel('Base URL', { exact: true }).fill('https://203.0.113.10/v1/');
    // Create validates policy but does not contact the reserved synthetic endpoint.
    await models.getByRole('button', { name: 'Save custom provider', exact: true }).click();
    const saved = await until(() => read('/custom-providers'), data => data.providers.some(provider => provider.display_name === displayName), 'custom provider persisted');
    providerID = saved.providers.find(provider => provider.display_name === displayName).id;
    assert.ok(!JSON.stringify(saved).includes(secret), 'stored custom key remains redacted');
    const custom = models.locator(`[data-custom-provider="${providerID}"]`);
    await custom.getByLabel('Model ID', { exact: true }).fill(modelID);
    await custom.getByLabel('Display label (optional)', { exact: true }).fill(`Synthetic model ${suffix}`);
    await custom.getByRole('button', { name: 'Add model', exact: true }).click();
    const catalog = await until(() => read('/models'), data => data.models.some(model => model.provider_id === providerID && model.id.includes(modelID)), 'manual custom model catalog');
    const model = catalog.models.find(model => model.provider_id === providerID && model.id.includes(modelID));
    assert.equal(model.dispatchable, true);
    await until(() => custom.getByLabel('Model ID', { exact: true }).inputValue(), value => value === '', 'model draft canonical reset');
    const cheap = models.locator('.provider-tier').filter({ hasText: 'cheap' }).first();
    await cheap.locator('select').selectOption(model.id);
    await until(() => read('/settings/tier-models'), data => data.cheap === model.id, 'fixed cheap tier mapping');
    await models.locator('#provider-default-tier').selectOption('cheap');
    await until(() => read('/settings/models/default'), data => data.tier === 'cheap', 'global default tier');
    for (const effort of ['low', 'medium', 'high', 'xhigh', 'max', 'off']) {
      await models.locator('#provider-default-effort').selectOption(effort);
      await until(() => read('/settings/reasoning-effort'), data => data.value === effort, `effort ${effort}`);
      await until(() => models.locator('#provider-default-effort').isEnabled(), Boolean, 'effort canonical refresh settled');
    }
    const context = models.locator('.provider-context').filter({ hasText: `Synthetic model ${suffix}` }).first();
    await context.locator('summary').click();
    await context.getByLabel('Context token limit', { exact: true }).fill('8000');
    await context.getByLabel('Compact threshold tokens', { exact: true }).fill('6000');
    await context.getByLabel('Retained history %', { exact: true }).fill('30');
    await context.getByRole('button', { name: 'Apply context overrides', exact: true }).click();
    await until(() => read('/settings/model-context'), data => data.overrides[model.genai_name]?.max_tokens === 8000, 'resolved-model context persisted');
    await until(() => context.getByRole('button', { name: 'Reset overrides', exact: true }).isEnabled(), Boolean, 'context canonical refresh');
    await context.getByLabel('Compact threshold tokens', { exact: true }).fill('9000');
    await context.getByRole('button', { name: 'Apply context overrides', exact: true }).click();
    await context.getByText('Compact threshold must be below the context limit', { exact: true }).waitFor();
    assert.equal(await context.getByLabel('Compact threshold tokens', { exact: true }).inputValue(), '9000');
    assert.equal((await read('/settings/model-context')).overrides[model.genai_name].compact_threshold, 6000);
    await context.getByRole('button', { name: 'Discard context draft', exact: true }).click();
    assert.equal(await context.getByLabel('Compact threshold tokens', { exact: true }).inputValue(), '6000');
    await context.getByRole('button', { name: 'Reset overrides', exact: true }).click();
    await until(() => read('/settings/model-context'), data => !data.overrides[model.genai_name], 'context inheritance restored');

    await category('Connections');
    await connections.getByText('Web search', { exact: true }).waitFor();
    for (const provider of ['tavily', 'exa']) {
      const row = connections.locator('.connection-secret').filter({ hasText: provider }).first();
      await row.getByLabel('New API key', { exact: true }).fill(secret);
      await row.getByRole('button', { name: 'Apply search key', exact: true }).click();
      await until(() => read('/web-search'), state => state.providers[provider].removable, `${provider} stored key`);
      await until(() => row.getByLabel('New API key', { exact: true }).inputValue(), value => value === '', 'search key write-only reset');
    }
    await connections.getByRole('combobox', { name: 'Active provider', exact: true }).selectOption('exa');
    await until(() => read('/web-search'), state => state.selected === 'exa', 'active search provider');
    assert.ok(!JSON.stringify(await read('/web-search')).includes(secret));
    const org = connections.getByLabel('Organization login (blank for personal account)', { exact: true });
    if (await org.count()) {
      await org.fill('invalid/name');
      assert.equal(await connections.getByRole('link', { name: 'Set up GitHub App (opens GitHub)', exact: true }).count(), 0);
      await org.fill('synthetic-org');
      const setup = connections.getByRole('link', { name: 'Set up GitHub App (opens GitHub)', exact: true });
      assert.equal(await setup.getAttribute('href'), '/api/v1/auth/github/app/new?owner=synthetic-org');
      assert.equal(await setup.getAttribute('target'), '_blank');
      await org.fill('');
    }
    assert.equal(await connections.getByLabel('New personal access token', { exact: true }).getAttribute('type'), 'password');
    await connections.getByLabel('New personal access token', { exact: true }).fill(secret);
    await connections.getByRole('button', { name: 'Cancel PAT replacement', exact: true }).click();
    assert.equal(await connections.getByLabel('New personal access token', { exact: true }).inputValue(), '');
    assert.equal(await connections.getByRole('option', { name: 'Off', exact: true }).count(), 0, 'no new GitHub/search Off policy');
    for (const provider of ['tavily', 'exa']) {
      const row = connections.locator('.connection-secret').filter({ hasText: provider }).first();
      await acceptDialog(() => row.getByRole('button', { name: 'Remove stored search key…', exact: true }).click());
      await until(() => read('/web-search'), state => !state.providers[provider].set, `${provider} stored key removed`);
      await until(() => row.getByLabel('New API key', { exact: true }).isEnabled(), Boolean, 'search delete settled');
    }
    assert.ok(!(await settings.textContent()).includes(secret), 'secret never appears in visible feedback/summary');
    const storage = await page.evaluate(() => JSON.stringify([Object.entries(localStorage), Object.entries(sessionStorage)]));
    assert.ok(!storage.includes(secret), 'no credential persistence in browser storage');
    assert.deepEqual(failures, []);
    return { providerID, modelID, checks: ['write-only provider keys', 'real SSRF rejection and draft retention', 'manual custom model catalog', 'fixed tier/default', 'all effort values', 'context override/reset', 'search keys/selection', 'GitHub setup/PAT-cancel presentation'], limitations: ['No external discovery or inference requested', 'No GitHub/PAT validation/installation or Codex consent performed', 'Private-host positive revoke requires separately seeded synthetic grant'] };
  } catch (error) {
    primaryError = error;
    throw error;
  } finally {
    try {
      await restoreProvidersRuntime({request, baseURL, providerID, displayName,
        before: {tier: beforeTier, default: beforeDefault, effort: beforeEffort, search: beforeSearch}});
    } catch (error) {
      if (primaryError) throw new AggregateError([primaryError, error], 'provider case and restoration failed');
      throw error;
    } finally { page.off('pageerror', onPageError); }
  }
}
module.exports = { runProvidersRuntime, restoreProvidersRuntime };

// Response-fixture-only projection. Never navigate to consent or call a provider.
async function runProvidersFixtures({ page, isolated }) {
  assert.equal(isolated, true);
  let codex = { connected: false, pending_login: false, models: [] };
  let busyStart = true;
  let heldTestResponse;
  let testAdmitted;
  const writes = [];
  const match = '**/api/v1/**';
  const route = async route => {
    const request = route.request();
    const path = new URL(request.url()).pathname.replace('/api/v1', '');
    const reply = (value, status = 200) => route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(value) });
    if (path === '/auth/codex/status') return reply(codex);
    if (path === '/custom-providers/test') {
      writes.push(path);
      if (heldTestResponse) {
        const response = heldTestResponse;
        testAdmitted();
        return reply(await response);
      }
      return reply({ ok: true, status: 200, models: ['synthetic-discovered-one', 'synthetic-discovered-two'], error: null });
    }
    if (path === '/auth/codex/start') {
      writes.push(path);
      if (busyStart) return reply({ error: 'synthetic callback port busy' }, 409);
      codex = { ...codex, pending_login: true };
      return reply({ authorize_url: 'https://auth.invalid/synthetic-consent' });
    }
    if (path === '/auth/codex/complete') {
      writes.push(path);
      return reply({ error: 'synthetic declined redirect' }, 422);
    }
    if (path.startsWith('/auth/codex/') && request.method() !== 'GET') throw new Error('Unexpected Codex fixture write');
    return route.fallback();
  };
  await page.route(match, route);
  const settings = page.getByRole('dialog', { name: 'Settings', exact: true });
  if (!await settings.isVisible()) await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
  await settings.getByRole('button', { name: 'Models & providers', exact: true }).click();
  const view = settings.getByTestId('settings-providers');
  try {
    await view.getByRole('button', { name: 'Refresh providers', exact: true }).click();
    for (const ok of [true, false]) {
      let release;
      heldTestResponse = new Promise(resolve => { release = resolve; });
      const admitted = new Promise(resolve => { testAdmitted = resolve; });
      await view.locator('#provider-catalog').selectOption('custom');
      await view.getByLabel('Display name', { exact: true }).fill('Discarded old test');
      await view.getByLabel('Base URL', { exact: true }).fill('https://203.0.113.10/v1/');
      await view.getByRole('button', { name: 'Check connection / discover models', exact: true }).click();
      await admitted;
      await settings.getByRole('button', { name: 'Close Settings', exact: true }).click();
      const guard = page.getByRole('dialog', { name: 'Unapplied changes', exact: true });
      await guard.getByRole('button', { name: 'Discard and continue', exact: true }).click();
      await settings.waitFor({ state: 'hidden' });
      await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
      await settings.getByRole('button', { name: 'Models & providers', exact: true }).click();
      await view.locator('#provider-catalog').selectOption('custom');
      await view.getByLabel('Display name', { exact: true }).fill('Replacement draft');
      const received = await withResponse(page, response => response.url().endsWith('/custom-providers/test'), async () => {
        release({ ok, status: ok ? 200 : 502, models: ['stale-discovered-model'], error: ok ? null : 'synthetic old failure' });
      });
      await received.finished();
      await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      assert.equal(await view.getByLabel('Display name', { exact: true }).inputValue(), 'Replacement draft');
      assert.equal(await view.getByLabel('stale-discovered-model', { exact: true }).count(), 0);
      assert.equal(await view.getByText(/Model-list request succeeded|Connection\/model-list check failed/).count(), 0, 'old result cannot decorate replacement draft');
      heldTestResponse = undefined;
      await view.getByRole('button', { name: 'Discard custom provider draft', exact: true }).click();
    }
    const beforeDiscovery = writes.length;
    await view.locator('#provider-catalog').selectOption('custom');
    await view.getByLabel('Display name', { exact: true }).fill('Synthetic discovery draft');
    await view.getByLabel('Base URL', { exact: true }).fill('https://203.0.113.10/v1/');
    await view.getByLabel('API key (optional for keyless endpoints)', { exact: true }).fill('synthetic-discovery-secret');
    await view.getByRole('button', { name: 'Check connection / discover models', exact: true }).click();
    await view.getByText('Model-list request succeeded (2 models). This does not verify inference or every model.', { exact: true }).waitFor();
    await view.getByLabel('synthetic-discovered-one', { exact: true }).check();
    assert.equal(await view.getByLabel('synthetic-discovered-two', { exact: true }).isChecked(), false);
    assert.equal(await view.getByLabel('Display name', { exact: true }).inputValue(), 'Synthetic discovery draft');
    await view.getByRole('button', { name: 'Discard custom provider draft', exact: true }).click();
    assert.equal(await view.getByLabel('API key (optional for keyless endpoints)', { exact: true }).inputValue(), '');
    assert.equal(writes.length, beforeDiscovery + 1, 'test does not create a saved provider');

    await view.locator('#provider-catalog').selectOption('codex');
    await view.getByRole('button', { name: 'Start / reconnect sign-in', exact: true }).click();
    await view.getByText('Could not start Codex sign-in. Callback port may be busy; refresh status and retry.', { exact: true }).waitFor();
    assert.equal(await view.getByRole('link', { name: 'Continue sign-in at provider', exact: true }).count(), 0);
    busyStart = false;
    await view.getByRole('button', { name: 'Start / reconnect sign-in', exact: true }).click();
    const consent = view.getByRole('link', { name: 'Continue sign-in at provider', exact: true });
    await consent.waitFor();
    assert.equal(await consent.getAttribute('href'), 'https://auth.invalid/synthetic-consent');
    assert.equal(await consent.getAttribute('target'), '_blank');
    assert.equal(await consent.getAttribute('rel'), 'noopener noreferrer');
    const redirect = view.getByLabel('Complete redirect address', { exact: true });
    await redirect.fill('http://localhost:1455/auth/callback?code=synthetic&state=synthetic');
    await view.getByRole('button', { name: 'Complete sign-in', exact: true }).click();
    await view.getByText('Request failed or its outcome is uncertain. Draft retained; reload to reconcile before retrying.', { exact: true }).waitFor();
    assert.equal(await redirect.getAttribute('type'), 'password');
    assert.ok((await redirect.inputValue()).includes('code=synthetic'));
    assert.equal(await view.getByText(/^Connected ·/).count(), 0, 'pending or failed consent never claims connected');
    return { kind: 'response-fixture-only', checks: ['root discard invalidates held custom-test success/failure', 'model-list success projects selectable IDs without save', 'Codex callback-port conflict', 'consent link is pending not connected', 'failed redirect preserves memory-only draft'], limitations: ['No real provider request, browser consent or Codex success performed'] };
  } finally {
    await page.unroute(match, route);
  }
}
module.exports.runProvidersFixtures = runProvidersFixtures;
