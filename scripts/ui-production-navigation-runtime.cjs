// Actual compiled UI/browser history; setup messages still cross the real dispatcher.
const assert = require('node:assert/strict');

module.exports.runNavigationParity = async ({page, api, check, until, agent:previous, awaitProcessed}) => {
  const agent = await api('POST','agents',{title:'Navigation proof'});
  const initial = await api('POST',`agents/${agent.id}/priority`,{payload:'UI lifecycle long reading transcript.'});
  await awaitProcessed(initial.id);
  const rows = () => api('GET',`agents/${agent.id}/history?limit=100&order=asc`);
  const composer = () => page.locator('.cv-composer-text');
  const transcript = () => page.locator('.cv-transcript');
  const originalDraft = await composer().inputValue();
  let startDraft = '';
  const reading = () => transcript().evaluate(element => {
    const top = element.getBoundingClientRect().top;
    const first = [...element.querySelectorAll('[data-entry-id]')].find(row => row.getBoundingClientRect().bottom > top);
    return {top:element.scrollTop, max:element.scrollHeight-element.clientHeight,
      id:first?.dataset.entryId, offset:first ? first.getBoundingClientRect().top-top : null};
  });
  const select = async () => {
    await page.locator('.ui-shell-agent-row').filter({hasText:agent.title}).first().click();
    await until(() => transcript().getAttribute('id'), id=>id===`production-history-${agent.id}`, 'actual conversation selected');
  };
  let mutationCount = 0;
  const track = request => {
    if (request.method() === 'POST' && /\/agents(?:\/|$)/.test(new URL(request.url()).pathname)) mutationCount++;
  };
  page.on('request', track);
  try {
    await check('browser Back Forward restores per-conversation drafts without create or send', async () => {
      await select();
      await until(() => page.evaluate(() => location.hash), hash => hash === '#saturn/chat/' + agent.id, 'canonical agent route');
      await until(() => transcript().innerText(), text => text.includes('Section-39'), 'long real provider reply completed');
      assert.equal(await transcript().locator('table').count(),1,'safe Markdown table restored');
      await transcript().getByRole('button',{name:'Copy code',exact:true}).click();
      assert.equal((await page.evaluate(()=>navigator.clipboard.readText())).trimEnd(),'synthetic-code-copy');
      await composer().fill('Unsent navigation conversation draft.');
      const mark = mutationCount;
      await page.getByRole('button',{name:'New chat',exact:true}).click();
      await until(() => page.evaluate(() => location.hash), hash => hash === '#saturn/new', 'new-chat route');
      startDraft = await composer().inputValue();
      await composer().fill('Unsent navigation start draft.');
      await select();
      assert.equal(await composer().inputValue(), 'Unsent navigation conversation draft.');
      await page.goBack();
      await until(() => composer().inputValue(), text => text === 'Unsent navigation start draft.', 'Back restores start draft');
      await page.goForward();
      await until(() => composer().inputValue(), text => text === 'Unsent navigation conversation draft.', 'Forward restores agent draft');
      assert.equal(mutationCount,mark,'routing has zero creation/message POSTs');
      await page.reload();
      await until(() => transcript().getAttribute('id'), id=>id===`production-history-${agent.id}`, 'canonical URL restores after compiled App reload');
      assert.equal(await composer().inputValue(), 'Unsent navigation conversation draft.');
    });
    await check('dirty Back Keep retry Discard Forward preserves both browser entries and drafts under rapid input', async () => {
      const previousRow = page.locator('.ui-shell-agent-row').filter({hasText:previous.title}).first();
      await previousRow.click();
      await composer().fill('R13 unsent A draft.');
      const a = await page.evaluate(()=>({hash:location.hash,index:history.state.saturnUiIndex}));
      await select(); await composer().fill('R13 unsent B draft.');
      const b = await page.evaluate(()=>({hash:location.hash,index:history.state.saturnUiIndex}));
      const length = await page.evaluate(()=>history.length);
      const mark = mutationCount;
      await page.getByRole('button',{name:'Open Settings',exact:true}).click();
      const settings=page.locator('#settings-lane-dialog');
      await settings.getByRole('button',{name:'Account',exact:true}).click();
      await page.locator('#production-display-name').fill('Unapplied R13 browser draft');
      const guard = page.locator('#production-settings-close');
      const stableB = async () => {
        await until(()=>page.evaluate(()=>({hash:location.hash,index:history.state.saturnUiIndex})), value=>value.hash===b.hash && value.index===b.index,'rollback restores the original B entry');
        assert.equal(await composer().inputValue(),'R13 unsent B draft.');
        assert.equal(await page.locator('#production-display-name').inputValue(),'Unapplied R13 browser draft');
      };
      for (let attempt=0;attempt<2;attempt++) {
        await page.goBack(); await guard.waitFor(); await stableB();
        if (attempt===0) {
          await page.evaluate(()=>{history.back();history.back();});
          await stableB();
        }
        await guard.getByRole('button',{name:'Keep editing',exact:true}).click();
        await guard.waitFor({state:'detached'}); await stableB();
      }
      await page.goBack(); await guard.waitFor(); await stableB();
      await guard.getByRole('button',{name:'Discard and continue',exact:true}).click();
      await settings.waitFor({state:'detached'});
      await until(()=>composer().inputValue(),value=>value==='R13 unsent A draft.','Discard selects A without losing its draft');
      assert.deepEqual(await page.evaluate(()=>({hash:location.hash,index:history.state.saturnUiIndex})),a);
      await page.goForward();
      await until(()=>composer().inputValue(),value=>value==='R13 unsent B draft.','Forward returns to preserved B');
      assert.deepEqual(await page.evaluate(()=>({hash:location.hash,index:history.state.saturnUiIndex})),b);
      assert.equal(await page.evaluate(()=>history.length),length,'guard creates and overwrites no history entry');
      assert.equal(mutationCount,mark,'guarded routing never creates or sends');
      await composer().fill('Unsent navigation conversation draft.');
    });
    await check('reading anchor survives navigation and a delivered queued tail until Jump to latest', async () => {
      await select();
      await until(reading, position => position.max > 100, 'scrollable real conversation');
      await transcript().evaluate(element => { element.scrollTop=Math.max(0,Math.round((element.scrollHeight-element.clientHeight)/2)); element.dispatchEvent(new Event('scroll')); });
      await page.getByRole('button',{name:'Jump to latest',exact:true}).waitFor();
      const before = await reading();
      assert(before.id,'stable visible message identity');
      await page.getByRole('button',{name:'New chat',exact:true}).click();
      await page.goBack();
      await until(reading, value => value.id === before.id && Math.abs(value.offset-before.offset)<=2, 'same reading anchor after Back');
      await api('POST','dispatcher/pause',{});
      try {
        const text='UI lifecycle reading unseen tail.';
        const queued=await api('POST',`agents/${agent.id}/inbox`,{payload:text});
        await until(() => page.locator('.cv-queue').innerText(), value => value.includes(text), 'real queued tail');
        const queuedPosition=await reading();
        assert.equal(queuedPosition.id,before.id);
        assert(Math.abs(queuedPosition.offset-before.offset)<=2,'queue does not jump reading position');
        await api('POST','dispatcher/resume',{});
        await awaitProcessed(queued.id);
        await until(rows, value => value.some(row => JSON.stringify(row.content).includes('Runtime reply retained for: '+text)), 'tail completed and persisted');
        await until(reading, value => value.id === before.id && Math.abs(value.offset-before.offset)<=2, 'delivered tail preserves anchor');
        const jump = page.getByRole('button',{name:/^Jump to latest · \d+ new$/});
        await jump.click();
        await until(reading, value => Math.abs(value.max-value.top)<=2, 'Jump resumes following actual bottom');
      } finally { await api('POST','dispatcher/resume',{}); }
    });
    await check('composer auto-grow and manual drag keyboard heights survive chat switches with narrow reduced-motion clamps', async () => {
      const viewport = page.viewportSize();
      await select();
      const saved = await composer().inputValue();
      const height = () => composer().evaluate(element=>element.getBoundingClientRect().height);
      const handle = () => page.getByRole('button',{name:'Composer height',exact:true});
      try {
        await composer().fill('Short.');
        const minimum = await height();
        const long = Array.from({length:70},(_,i)=>`Unsent composer sizing line ${i}.`).join('\n');
        await composer().fill(long);
        await until(height, value=>value>minimum+50 && value<=360,'actual default auto-grow');
        await composer().fill('Short.');
        await until(height, value=>Math.abs(value-minimum)<=2,'automatic shrink');
        await handle().focus();
        await handle().press('ArrowUp');
        await handle().press('ArrowUp');
        await until(height, value=>value>=minimum+46,'keyboard manual height');
        const keyboard = await height();
        await composer().fill(long);
        await until(height, value=>Math.abs(value-keyboard)<=2,'manual height wins over auto-grow');
        const box = await handle().boundingBox(); assert(box);
        await page.mouse.move(box.x+box.width/2,box.y+box.height/2);
        await page.mouse.down(); await page.mouse.move(box.x+box.width/2,box.y-80,{steps:8}); await page.mouse.up();
        await until(height, value=>value>keyboard+60,'real drag grows composer');
        const dragged = await height();
        await page.getByRole('button',{name:'New chat',exact:true}).click();
        assert.equal(await page.getByRole('button',{name:'Auto size',exact:true}).count(),0,'other conversation does not inherit manual override');
        await select();
        assert.equal(await composer().inputValue(),long);
        await until(height,value=>Math.abs(value-dragged)<=2,'same conversation retains manual height');
        await handle().focus();
        for (let index=0;index<7;index++) await handle().press('ArrowUp');
        await until(height,value=>value>250,'manual height exceeds the upcoming narrow maximum');
        await page.emulateMedia({reducedMotion:'reduce'});
        await page.setViewportSize({width:390,height:480});
        if(await page.getByRole('button',{name:'Close navigation',exact:true}).count())await page.getByRole('button',{name:'Collapse sidebar',exact:true}).click();
        await until(()=>page.locator('.ui-shell-main').evaluate(node=>node.inert),value=>!value,'main composer is interactive after explicitly closing the remembered compact overlay');
        await until(height,value=>value<=216 && value>=34,'manual height clamps to narrow viewport');
        assert(await composer().evaluate(element=>element.getBoundingClientRect().right<=innerWidth));
        await page.getByRole('button',{name:'Auto size',exact:true}).click();
        await composer().fill('Short.');
        await until(height,value=>value<=minimum+2,'explicit Auto size resumes shrinking with reduced motion');
      } finally {
        await page.setViewportSize(viewport);
        await page.emulateMedia({reducedMotion:'no-preference'});
        if (await page.getByRole('button',{name:'Auto size',exact:true}).isVisible()) await page.getByRole('button',{name:'Auto size',exact:true}).click();
        await composer().fill(saved);
      }
    });
  } finally {
    page.off('request',track);
    // Preserve prior isolated-fixture drafts instead of silently sending/clearing them.
    await page.getByRole('button',{name:'New chat',exact:true}).click();
    await composer().fill(startDraft);
    await page.locator('.ui-shell-agent-row').filter({hasText:previous.title}).first().click();
    await composer().fill(originalDraft);
  }
};
