// Actual production UI -> isolated production AppState/router, in-memory DB.
// No API route interception, provider calls, or agent execution.
// See production_ui_tier_bindings in saturn/tests/agents/model_binding.rs.
const assert = require('node:assert/strict');
const {chromium} = require('playwright');
const {withResponse} = require('../../scripts/ui-observe-response.cjs');
const url = new URL(process.env.VIZ_URL);
url.searchParams.set("ui-production", "1");
assert(['localhost', '127.0.0.1', '[::1]'].includes(url.hostname), 'disposable loopback runtime required');
(async () => {
  const browser = await chromium.launch({headless:true, executablePath:process.env.BROWSER_EXECUTABLE, args:['--no-sandbox']});
  const context = await browser.newContext({viewport:{width:1440,height:1000}});
  const page = await context.newPage();
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  const rows = [];
  let id;
  const api = async (method, path, data) => {
    const response = await context.request.fetch(new URL(`/api/v1/${path}`, url).href, {method, data, headers:{Origin:url.origin}});
    assert(response.ok(), `${method} ${path}: ${response.status()} ${await response.text()}`);
    return response.status() === 204 ? null : response.json();
  };
  const drawer = () => page.locator('aside.ui-shell-loadout');
  const field = suffix => drawer().locator(`[id$="-model-${suffix}"]`);
  const open = async () => {
    await page.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first().click();
    if (await drawer().getAttribute('data-open') !== 'true') await page.getByRole('button',{name:'Open Loadout',exact:true}).click();
    const section = drawer().locator('[data-section="model"]');
    if (await section.getAttribute('data-open') !== 'true') await section.locator('.loadout-disclosure-toggle').click();
    await field('mode').waitFor({state:'visible'});
  };
  const save = async binding => {
    const tier = ['cheap','normal','powerful'].includes(binding);
    const expected = tier ? {model:null,model_tier:binding} : {model:binding,model_tier:null};
    const response = await withResponse(page, r => r.request().method() === 'PUT' && new URL(r.url()).pathname === `/api/v1/agents/${id}`,
      () => page.getByRole('button',{name:'Apply name, model and effort',exact:true}).click());
    assert.equal(response.status(), 200, await response.text());
    const sent = response.request().postDataJSON();
    const stored = await api('GET',`agents/${id}`);
    for (const field of ['model','model_tier']) {
      assert.equal(sent[field], expected[field], 'UI sends explicit binding identity, not a substituted model');
      assert.equal(stored[field], expected[field]);
    }
    await page.reload();
    await open();
    assert.equal(await field('mode').inputValue(), ['cheap','normal','powerful'].includes(binding) ? 'tier' : 'direct');
    assert.equal(await field(['cheap','normal','powerful'].includes(binding) ? 'tier' : 'configuration').inputValue(), binding);
    rows.push({binding, save:200, reload:'PASS'});
  };
  try {
    const cookie = process.env.LOADOUT_TIER_COOKIE;
    assert(cookie, 'synthetic fixture cookies required');
    await context.addCookies(cookie.split('; ').filter(pair => !pair.startsWith('saturn_operator=')).map(pair => {
      const split = pair.indexOf('=');
      return {name:pair.slice(0,split),value:pair.slice(split+1),url:url.origin};
    }));
    await api('POST','operator/session',{token:process.env.LOADOUT_TIER_OPERATOR_TOKEN});
    await api('POST','settings/tier-models',{cheap:'claude-sonnet-4-6',normal:'claude-sonnet-4-6',powerful:'claude-sonnet-4-6',default_tier:'normal',efforts:{cheap:'low',normal:'medium',powerful:'high'}});
    const inheritedLabel = () => drawer().locator('[data-section="model"]').getByLabel('Reasoning effort',{exact:true}).locator('option[value="inherit"]').textContent();
    id = (await api('POST','agents',{title:`Loadout tier proof ${Date.now()}`,model:'cheap'})).id;
    assert(id);
    await page.goto(url.href);
    await open();
    assert.equal(await field('mode').inputValue(), 'direct', 'legacy operator alias cheap remains a direct pin');
    assert.equal(await field('configuration').inputValue(), 'cheap');
    assert.equal(await inheritedLabel(), 'Inherit · medium', 'direct behavior unchanged');
    rows.push({legacy_operator_pin:'cheap',mode:'direct',reload:'PASS'});
    await field('mode').selectOption('direct');
    await field('configuration').selectOption('claude-sonnet-4-6');
    await save('claude-sonnet-4-6'); // direct-model control before exercising tiers
    for (const binding of ['cheap','normal','powerful']) {
      await field('mode').selectOption('tier');
      await field('tier').selectOption(binding);
      await save(binding);
      const expectedEffort = {cheap:'low',normal:'medium',powerful:'high'}[binding];
      assert.equal(await inheritedLabel(), `Inherit · ${expectedEffort}`, 'explicit tier label uses that slot, not default-tier tie winner');
      assert.equal((await api('GET',`agents/${id}`)).reasoning_effort, null, 'inherited effort remains unpinned');
      rows.push({tier_effort:binding,inherited:expectedEffort});
    }
    await field('tier').selectOption('cheap');
    await save('cheap');
    await api('POST','settings/tier-models',{cheap:'claude-sonnet-4-6'});
    const afterTierUpdate = await api('GET',`agents/${id}`);
    assert.equal(afterTierUpdate.model, null);
    assert.equal(afterTierUpdate.model_tier,'cheap','live tier change does not rewrite agent binding');
    await page.reload();
    await open();
    assert.equal(await field('tier').inputValue(), 'cheap');
    rows.push({live_tier_update:'PASS',persisted_binding:'cheap'});
    // The shipped legacy UI must not rebind a tier during unrelated saves.
    const title = (await api('GET',`agents/${id}`)).title;
    const legacy = new URL(url); legacy.searchParams.delete('ui-production');
    const openLegacy = async () => {
      const skip = page.getByRole('button',{name:'Skip',exact:true});
      if (await skip.isVisible()) await skip.click();
      await page.getByRole('button',{name:`Select agent ${(await api('GET',`agents/${id}`)).title}`,exact:true}).click();
      await page.getByRole('button',{name:'CONFIG',exact:true}).click();
      await page.getByPlaceholder('Personality, role, constraints...').waitFor({state:'visible'});
      await page.waitForFunction(() => !document.querySelector('textarea[placeholder="Personality, role, constraints..."]').disabled);
    };
    await page.goto(legacy.href);
    await page.getByRole('button',{name:'Skip',exact:true}).waitFor({state:'visible'});
    await openLegacy();
    const legacySave = async action => {
      const response = await withResponse(page, r => r.request().method()==='PUT' && new URL(r.url()).pathname===`/api/v1/agents/${id}`,action);
      assert.equal(response.status(),200,await response.text());
      return response.request().postDataJSON();
    };
    let sent = await legacySave(() => page.getByPlaceholder('Personality, role, constraints...').fill('Legacy unrelated edit'));
    assert.ok(!Object.hasOwn(sent,'model'), 'unrelated legacy edit omits model');
    assert.equal((await api('GET',`agents/${id}`)).model_tier,'cheap');
    // Reload re-hydrates the canonical tier rather than relying on local state.
    await page.reload(); await openLegacy();
    const modelPicker = page.locator('select').filter({has:page.locator('option[value="tier:cheap"]')});
    assert.equal(await modelPicker.inputValue(),'tier:cheap');
    assert.equal(await modelPicker.locator('option:checked').textContent(),'Tier · cheap');
    sent = await legacySave(() => modelPicker.selectOption('model:claude-sonnet-4-6'));
    assert.equal(sent.model,'claude-sonnet-4-6');
    assert.equal((await api('GET',`agents/${id}`)).model_tier,null);
    await api('PUT',`agents/${id}`,{model:null,model_tier:'cheap'});
    sent = await legacySave(() => page.getByPlaceholder('Personality, role, constraints...').fill('Stale direct view unrelated edit'));
    assert.ok(!Object.hasOwn(sent,'model'), 'stale direct snapshot must not echo a binding');
    assert.equal((await api('GET',`agents/${id}`)).model_tier,'cheap');
    sent = await legacySave(async () => {
      await page.getByPlaceholder('Personality, role, constraints...').fill('Flush on unmount');
      await page.getByRole('button',{name:'CHAT',exact:true}).click();
    });
    assert.ok(!Object.hasOwn(sent,'model'), 'unmount flush preserves binding');
    await page.getByTitle('Rename agent',{exact:true}).click();
    await page.getByPlaceholder('Agent name',{exact:true}).fill(title+' renamed');
    sent = await legacySave(() => page.getByPlaceholder('Agent name',{exact:true}).press('Enter'));
    assert.ok(!Object.hasOwn(sent,'model'), 'header rename preserves binding');
    assert.equal((await api('GET',`agents/${id}`)).model_tier,'cheap');
    await page.getByRole('button',{name:'CONFIG',exact:true}).click();
    sent = await legacySave(() => page.locator('select').filter({has:page.locator('option[value="model:claude-sonnet-4-6"]')}).first().selectOption(''));
    assert.equal(sent.model,null);
    const cleared = await api('GET',`agents/${id}`);
    assert.equal(cleared.model,null); assert.equal(cleared.model_tier,null);
    await api('PUT',`agents/${id}`,{model:'@tier:cheap',model_tier:null});
    await page.reload(); await openLegacy();
    const reloadedPicker = page.locator('select').filter({has:page.locator('option[value="model:@tier:cheap"]')});
    assert.equal(await reloadedPicker.inputValue(),'model:@tier:cheap');
    assert.equal(await reloadedPicker.locator('option:checked').textContent(),'@tier:cheap (unknown)');
    sent = await legacySave(() => page.getByPlaceholder('Personality, role, constraints...').fill('Preserve arbitrary direct alias'));
    assert.ok(!Object.hasOwn(sent,'model'));
    const directAlias = await api('GET',`agents/${id}`);
    assert.equal(directAlias.model,'@tier:cheap'); assert.equal(directAlias.model_tier,null);
    rows.push({legacy_arbitrary_direct_alias:'@tier:cheap',unrelated_save:200,reload:'PASS'});
    rows.push({legacy_unrelated_save:'PASS',legacy_direct_replacement:'PASS',legacy_default_clear:'PASS',reload:'PASS'});
    await api('PUT',`agents/${id}`,{model:null,model_tier:'cheap'});
    assert.deepEqual(errors, [], 'no browser runtime errors');
    console.log(JSON.stringify({result:'PASS',rows,browser_errors:errors},null,2));
  } finally {
    try { if (id) await api('POST',`agents/${id}/terminate`,{}); }
    finally { await context.close(); await browser.close(); }
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
