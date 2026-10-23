// Real API/dispatcher/SSE/history; only the model provider is scripted.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {chromium} = require('playwright-core');
const base = new URL(process.env.UI_RUNTIME_URL);
assert.equal(base.hostname, '127.0.0.1', 'disposable loopback gateway only');
const output = path.resolve(process.env.UI_RUNTIME_EVIDENCE);
fs.mkdirSync(output, {recursive: true});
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
  const failures = [], requests = [], history = [], errors = [];
  const browser = await chromium.launch({headless: true,
    ...(process.env.CHROMIUM_PATH ? {executablePath: process.env.CHROMIUM_PATH} : {})});
  const context = await browser.newContext({viewport: {width: 1440, height: 1000}});
  const api = async (method, endpoint, data) => {
    const response = await context.request.fetch(new URL('/api/v1/' + endpoint, base).href,
      {method, data, headers: {Origin: base.origin}});
    assert(response.ok(), `${method} ${endpoint}: ${response.status()} ${await response.text()}`);
    return response.status() === 204 ? null : response.json();
  };
  const check = async (name, action) => {
    try { await action(); console.log('PASS ' + name); }
    catch (error) { failures.push({name, error: error.message}); console.error('FAIL ' + name + ': ' + error.message); }
  };
  const page = await context.newPage();
  page.on('pageerror', error => errors.push(error.message));
  page.on('request', request => {
    const url = new URL(request.url());
    if (request.method() === 'POST' && /\/agents(?:\/[^/]+\/(?:priority|inbox))?$/.test(url.pathname))
      requests.push({method: request.method(), path: url.pathname});
  });
  await context.addInitScript(() => {
    localStorage.setItem('saturn_viz_tutorial_v2', JSON.stringify({completed: true}));
    window.lifecycle = {events: [], duplicates: []};
    const Native = window.EventSource;
    window.EventSource = class extends Native {
      constructor(...args) {
        super(...args);
        for (const type of ['agent.spawned', 'message.sent', 'message.processed',
          'agent.history_updated', 'agent.stream_chunk', 'agent.stream_end', 'agent.status_changed']) {
          this.addEventListener(type, event => {
            const data = JSON.parse(event.data);
            window.lifecycle.events.push({type, id: data.id, agent_id: data.agent_id,
              status: data.status, urgency: data.urgency,
              entry: data.entry && {role: data.entry.role, from: data.entry.from,
                seq: data.entry.seq, message_id: data.entry.message_id}});
            window.lifecycle.events = window.lifecycle.events.slice(-200);
          });
        }
      }
    };
    window.addEventListener('DOMContentLoaded', () => {
      new MutationObserver(() => {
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
    const created = page.waitForResponse(response => response.request().method() === 'POST' &&
      new URL(response.url()).pathname === '/api/v1/agents');
    await page.locator('.cv-send').click();
    agent = await (await created).json();
    assert(agent.id, 'actual create response supplies agent identity');
    await until(rows, value => value.some(row => bodyText(row).includes(reply(first))), 'first reply persisted');
    await check('one create and one composer', async () => {
      assert.equal(requests.filter(r => r.path === '/api/v1/agents').length, 1);
      assert.equal(await input.count(), 1);
    });
    await check('completed assistant reply stays visible', async () => {
      await until(() => transcript().innerText(), value => value.includes(reply(first)), 'persisted assistant in UI', 1500);
      await sleep(300);
      assert((await transcript().innerText()).includes(reply(first)));
    });
    await check('priority first send has no queue or duplicate', async () => {
      assert.equal(await page.locator('.cv-queue-item').count(), 0);
      assert.deepEqual(await page.evaluate(() => window.lifecycle.duplicates), []);
    });
    await check('neutral automatic agent name excludes the first message', async () => {
      assert.match(agent.title, /^Agent \d+$/);
      assert(!agent.title.includes(first));
    });
    await page.reload();
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    await page.locator('.ui-shell-agent-row').filter({hasText: agent.title}).first().click();
    await check('durable reply survives reload', async () => {
      await until(() => transcript().innerText(), value => value.includes(reply(first)), 'reply after reload', 1500);
    });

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

    await api('POST', 'dispatcher/pause');
    const normal = 'UI lifecycle explicitly normal send.';
    const queued = await api('POST', `agents/${agent.id}/inbox`, {payload: normal});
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
      assert((await page.locator('.ui-shell-header').innerText()).includes('Launcher Beta'));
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
      await search.fill('');
      const first=palette.getByRole('option').first();await first.hover();await search.focus();
      await search.press('ArrowUp');await sleep(150);
      assert.match(await palette.getByRole('option',{selected:true}).textContent(),/Review 20/);
      assert(await palette.locator('.ui-shell-launcher-results').evaluate(node=>node.scrollTop>0));
      await search.press('Enter');await until(()=>palette.count(),n=>n===0,'long-list Enter closes');
      assert((await page.locator('.ui-shell-header').innerText()).includes('Review 20'));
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
      assert((await page.locator('.ui-shell-header').innerText()).includes('Review 12'));
    });
    await check('no uncaught browser error', async () => assert.deepEqual(errors, []));
    await page.screenshot({path: path.join(output, 'completed-chat.png')});
  } catch (error) {
    failures.push({name: 'runtime/browser setup or lifecycle', error: error.stack});
  } finally {
    const observed = await page.evaluate(() => window.lifecycle).catch(() => null);
    const visible = await page.locator('body').innerText().catch(() => 'Page unavailable');
    await page.screenshot({path: path.join(output, 'final-browser.png')}).catch(() => {});
    fs.writeFileSync(path.join(output, 'browser.json'), JSON.stringify({agent: agent &&
      {id: agent.id, title: agent.title}, requests, history, observed, errors, failures,
      visible: visible.slice(0, 12000)}, null, 2));
    await browser.close();
  }
  assert.deepEqual(failures, [], 'actual runtime lifecycle regressions');
  console.log('PASS actual runtime chat lifecycle');
})().catch(error => {console.error(error); process.exitCode = 1;});
