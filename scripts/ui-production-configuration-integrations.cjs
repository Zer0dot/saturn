// Actual same-head runtime only: definitions seeded in an empty disposable DB.
const assert = require('node:assert/strict');

module.exports.runIntegrationConfiguration = async ({page, api, check, until, settings, open, category, close}) => {
  const editor = () => page.locator('#production-shared-editor-dialog');
  const confirm = () => page.locator('#production-integration-confirm');
  const inventory = () => api('GET', 'integrations');
  const selectItem = async name => {
    await settings().locator('.settings-split-row').filter({has:page.locator('.settings-split-name', {hasText:name})}).click();
  };
  const closeEditor = async () => {
    await editor().getByRole('button', {name:'Cancel', exact:true}).click();
    await editor().waitFor({state:'detached'});
  };
  await check('complete integration inventory and safe details cover all five kinds, orphan and terminated associations', async () => {
    const rows = await inventory();
    for (const kind of ['http','mcp','schedule','webhook','watcher']) assert(rows.some(row => row.id === `ui-${kind}-fixture` && row.kind === kind));
    assert.deepEqual(rows.find(row => row.id === 'ui-orphan-fixture').agents, []);
    assert(rows.find(row => row.id === 'ui-http-fixture').agents.includes('ui-fixture-terminated'));
    assert(!JSON.stringify(rows).includes('SENTINEL'));
    await open(); await category('Integrations');
    for (const [label, expected] of [['HTTP','method'], ['MCP','inspect_fixture'], ['schedule','UI schedule message'], ['webhook','UI webhook context'], ['watcher','echo harmless-fixture']]) {
      await selectItem(`UI ${label} fixture`);
      await until(() => settings().innerText(), text => text.includes(expected), label + ' safe detail loaded');
      const text = await settings().innerText();
      assert(!text.includes('SENTINEL'), label + ' detail redacted');
      if (!['HTTP'].includes(label)) assert.equal(await settings().getByRole('button', {name:'Open shared editor', exact:true}).count(), 0);
    }
    await selectItem('UI orphan fixture');
    await until(() => settings().innerText(), text => text.includes('bot'), 'orphan Bot detail decoded');
    assert((await settings().innerText()).includes('Unattached'));
    assert.equal(await settings().getByRole('button', {name:'Open shared editor', exact:true}).count(), 0, 'orphan editing requires explicit attachment');
  });
  let created;
  await check('HTTP create, immutable auth edit, canonical reload and actual guarded Test refusal', async () => {
    await open(); await category('Integrations');
    await settings().locator('#production-http-target').selectOption('ui-fixture-active');
    await settings().getByRole('button', {name:'Create HTTP integration', exact:true}).click();
    await editor().waitFor();
    await editor().getByLabel('Name', {exact:true}).fill('UI HTTP browser created');
    await editor().getByLabel('URL', {exact:true}).fill('https://example.com/fixture');
    await editor().getByLabel('Tool name', {exact:true}).fill('ui_browser_http_created');
    await editor().getByLabel('Tool description', {exact:true}).fill('Read disposable runtime health');
    await editor().getByRole('button', {name:'Create', exact:true}).click();
    await until(inventory, rows => rows.some(row => row.name === 'UI HTTP browser created'), 'HTTP created in real DB');
    created = (await inventory()).find(row => row.name === 'UI HTTP browser created').id;
    await until(() => editor().getByLabel('Authentication', {exact:true}).isDisabled(), Boolean, 'saved immutable auth');
    await editor().getByLabel('Name', {exact:true}).fill('UI HTTP browser renamed');
    await editor().getByLabel('Non-secret headers (JSON)', {exact:true}).fill('{"X-Ui-Test":"yes"}');
    await editor().getByRole('button', {name:'Apply', exact:true}).click();
    await until(inventory, rows => rows.some(row => row.id === created && row.name === 'UI HTTP browser renamed'), 'HTTP edit canonical DB');
    await until(() => editor().getByRole('button', {name:'Cancel', exact:true}).isEnabled(), Boolean, 'HTTP editor settled');
    await closeEditor();
    await selectItem('UI HTTP browser renamed');
    await settings().getByRole('button', {name:'Open shared editor', exact:true}).click();
    await until(() => editor().getByLabel('Non-secret headers (JSON)', {exact:true}).inputValue(), text => text.includes('X-Ui-Test'), 'HTTP reopen preserves headers');
    await closeEditor();
    await selectItem('UI HTTP fixture');
    await settings().getByRole('button', {name:'Open shared editor', exact:true}).click();
    await until(() => editor().getByLabel('URL', {exact:true}).inputValue(), value => value === 'http://127.0.0.1:8080/health', 'stored denied-target fixture loaded');
    const before = await editor().getByLabel('Name', {exact:true}).inputValue();
    await editor().getByRole('button', {name:'Test saved HTTP definition', exact:true}).click();
    await until(() => editor().innerText(), text => text.includes('HTTP test failed or was refused'), 'real SSRF rejection without bypass');
    assert.equal(await editor().getByLabel('Name', {exact:true}).inputValue(), before, 'test refusal retains definition');
    assert.equal(await editor().getByRole('button', {name:'Apply', exact:true}).isDisabled(), true, 'no unsaved mutation invented');
    await closeEditor();
  });
  await check('manual shared and final attachment removal truthfully reconcile actual membership/deletion', async () => {
    await close(); await settings().waitFor({state:'detached'});
    await page.keyboard.press('Control+e');
    const palette = page.getByRole('dialog', {name:'Agents', exact:true});
    await palette.getByRole('combobox').fill('UI fixture agent');
    await palette.getByRole('option').filter({hasText:'UI fixture agent'}).click();
    await palette.waitFor({state:'detached'});
    await page.getByRole('button', {name:'Open Loadout', exact:true}).click();
    const loadout = page.locator('.ui-shell-loadout');
    await loadout.getByRole('button', {name:'Refresh Loadout', exact:true}).click();
    // Loadout sections are disclosures (#487); a closed body is inert and collapsed.
    const integrations = loadout.locator('section.loadout-disclosure[data-section="integrations"]');
    if (await integrations.getAttribute('data-open') !== 'true') await integrations.locator('button.loadout-disclosure-toggle').click();
    await until(() => integrations.getAttribute('data-open'), value => value === 'true', 'Loadout integrations section open');
    await loadout.getByRole('button', {name:'Remove UI HTTP fixture', exact:true}).click();
    await until(() => confirm().innerText(), text => text.includes('Only this agent'), 'shared detach impact');
    await confirm().getByRole('button', {name:'Confirm remove attachment', exact:true}).click();
    await confirm().waitFor({state:'detached'});
    assert.deepEqual((await inventory()).find(row => row.id === 'ui-http-fixture').agents, ['ui-fixture-terminated']);
    await loadout.getByRole('button', {name:'Remove UI watcher fixture', exact:true}).click();
    await until(() => confirm().innerText(), text => text.includes('last attachment'), 'truthful watcher final-delete impact');
    await confirm().getByRole('button', {name:'Confirm remove attachment', exact:true}).click();
    await confirm().waitFor({state:'detached'});
    assert(!(await inventory()).some(row => row.id === 'ui-watcher-fixture'));
    await loadout.getByRole('button', {name:'Add integrations', exact:true}).click();
    const picker = page.getByRole('dialog', {name:'Add integrations', exact:true});
    await picker.getByRole('button', {name:'Attach UI orphan fixture', exact:true}).click();
    await picker.waitFor({state:'detached'});
    assert((await inventory()).find(row => row.id === 'ui-orphan-fixture').agents.includes('ui-fixture-active'));
    await page.getByRole('button', {name:'Close Loadout', exact:true}).click();
  });
  await check('global definition delete has explicit all-agent impact and removes the saved definition', async () => {
    await open(); await category('Integrations');
    await selectItem('UI schedule fixture');
    await settings().getByRole('button', {name:'Delete integration definition…', exact:true}).click();
    await until(() => confirm().innerText(), text => text.includes('Deletes the entire definition for all attached agents') && !text.includes('Verifying'), 'global delete impact');
    await confirm().getByRole('button', {name:'Confirm delete definition', exact:true}).click();
    await confirm().waitFor({state:'detached'});
    assert(!(await inventory()).some(row => row.id === 'ui-schedule-fixture'));
  });
  await check('skill inventory reads actual provenance, manual membership, usage and supporting text without authoring controls', async () => {
    await api('POST', 'skills', {name:'ui-runtime-read-skill', description:'UI runtime read fixture', body:'# UI supporting-file skill', when_to_use:'During UI runtime verification', files:[{path:'reference.md', content_base64:Buffer.from('Supporting file read from actual storage').toString('base64')}]});
    await api('POST', 'agents/ui-fixture-active/skills/ui-runtime-read-skill');
    await category('Skills');
    await selectItem('ui-runtime-read-skill');
    const support = settings().locator('details').filter({has:page.locator('summary', {hasText:/^reference\.md$/})});
    await support.locator('summary').click();
    await until(() => support.innerText(), text => text.includes('Supporting file read from actual storage'), 'actual supporting text opened');
    const text = await settings().innerText();
    assert(text.includes('by user') && text.includes('uses 0') && text.includes('During UI runtime verification'));
    await settings().getByRole('button', {name:'Open shared skill editor', exact:true}).click();
    await until(() => editor().innerText(), text => text.includes('Supporting file read from actual storage'), 'skill editor read-only supporting text');
    assert.equal(await editor().getByRole('button', {name:'Add supporting file', exact:true}).count(), 0);
    await closeEditor();
  });
  // Leave Settings open for the C1 suite; cleanup only browser-created definitions.
  if (created) await api('DELETE', `integrations/${created}`);
  await api('DELETE', 'skills/ui-runtime-read-skill');
  await category('General');
};
