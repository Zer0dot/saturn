// Real API/dispatcher/SSE/history; only the model provider is scripted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {loadManifest, identity, validateResults, observeBrowserErrors} = require('./ui-runtime-profile.cjs');
const manifest = loadManifest(process.env.UI_RUNTIME_MANIFEST, path.resolve(__dirname, '..'),
  execFileSync('git', ['rev-parse','HEAD'], {cwd:path.resolve(__dirname,'..'),encoding:'utf8'}).trim());
const runIdentity = identity(manifest);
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
  const failures = [], requests = [], history = [], errors = [], checks = [];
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
  page.on('request', request => {
    const url = new URL(request.url());
    if (request.method() === 'POST' && /\/agents(?:\/|$)/.test(url.pathname))
      requests.push({method: request.method(), path: url.pathname, at: Date.now()});
  });
  await context.addInitScript(() => {
    if (location.protocol === 'http:' || location.protocol === 'https:') {
      localStorage.setItem('saturn_viz_tutorial_v2', JSON.stringify({completed: true}));
    }
    window.lifecycle = {events: []};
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
                seq: data.entry.seq, message_id: data.entry.message_id}});
            window.lifecycle.events = window.lifecycle.events.slice(-200);
          });
        }
      }
    };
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
  const awaitProcessed = async id => until(() => page.evaluate(id => window.lifecycle.events.some(
    event => event.type === 'message.processed' && event.id === id), id), Boolean, 'canonical processed ' + id);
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
          checks, visible: visible.slice(0, 12000)}, null, 2));
      });
      await finish('final-context-close', () => context.close());
      await finish('final-browser-close', () => browser.close());
    });
  }
  recordResults(true);
  validateResults(manifest, {...runIdentity,complete:true,checks,failures,errors});
  assert.deepEqual(failures, [], 'actual runtime lifecycle regressions');
  console.log(`PASS focused runtime browser checks: ${checks.length} executed`);
})().catch(error => {console.error(error); process.exitCode = 1;});
