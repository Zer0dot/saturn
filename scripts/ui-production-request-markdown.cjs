'use strict';
// Real compiled App + deterministic loopback REST/SSE, not a live runtime/provider.
const assert=require('node:assert/strict'),fs=require('node:fs/promises'),path=require('node:path');
const {chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8174/');
assert(['127.0.0.1','localhost'].includes(base.hostname));
const prompt='Choose **bold** with `code`.\n\n- First\n- Second\n\n[Docs](https://example.com) [Unsafe](javascript:alert%281%29)\n\n<script>window.badMarkdown=1</script>';
const option='**Recommended** — use `safe`\n\n[Details](https://example.com)';
(async()=>{
 const browser=await chromium.launch({headless:true, ...(process.env.CHROMIUM_PATH?{executablePath:process.env.CHROMIUM_PATH}:{})}),ctx=await browser.newContext({viewport:{width:1440,height:1000},reducedMotion:'reduce'});
 await ctx.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
 await ctx.route('https://example.com/**',r=>r.fulfill({status:200,contentType:'text/html',body:'<title>Synthetic docs</title>'}));
 const page=await ctx.newPage(),errors=[],receipt={};page.on('pageerror',e=>errors.push(e.message));
 const out=process.env.UI_REQUEST_OUTPUT;if(out)await fs.mkdir(out,{recursive:true});
 const capture=async name=>{if(out)await page.screenshot({path:path.join(out,name+'.png')});};
 try{
  const asker={kind:'agent',id:'atlas'};
  const setup=await ctx.request.post(new URL('/__test/control',base).href,{data:{reset:true,callbacks:[
    {id:'markdown-question',asker,created_at:3,question:prompt,options:[option,'Plain option']},
    {id:'question-batch',asker,created_at:4,question:'Two follow-ups',options:[],sub_questions:[
      {question:'First follow-up',options:[]},{question:'Second follow-up',options:['One','Two']}
    ]}
  ]}});
  assert(setup.ok());
  await page.goto(new URL('?ui-production=1',base).href);await page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().click();
  const card=page.locator('[data-request-id="markdown-question"]');await card.waitFor();await capture('request-before-assert');
  assert.equal(await card.locator('.cv-question-prompt strong').textContent(),'bold');
  assert.equal(await card.locator('.cv-question-prompt li').count(),2);
  assert.equal(await card.locator('.cv-question-prompt code').textContent(),'code');
  assert.equal(await card.locator('script').count(),0);assert.equal(await page.evaluate(()=>window.badMarkdown),undefined);
  assert.equal(await card.locator('a[href^="javascript:"]').count(),0);
  assert.equal(await card.locator('a[href="https://example.com"]').count(),2);
  assert.equal(await card.locator('button button, button a').count(),0,'no nested interactive option descendants');
  const choice=card.getByRole('button',{name:'Recommended — use safe Details',exact:true});
  // Click rendered bold label (not only programmatic selection-button click).
  const before=await choice.evaluate(n=>getComputedStyle(n.parentElement).backgroundColor);
  const labelBox=await card.locator('.cv-option strong').boundingBox();assert(labelBox);
  await page.mouse.click(labelBox.x+labelBox.width/2,labelBox.y+labelBox.height/2);
  const draft=card.locator('textarea');assert.equal(await draft.inputValue(),option,'raw answer, not stripped Markdown');
  await page.waitForFunction(()=>document.querySelector('.cv-option-select')?.getAttribute('aria-pressed')==='true');
  assert.notEqual(await choice.evaluate(n=>getComputedStyle(n.parentElement).backgroundColor),before,'selected option remains visibly selected');
  await capture('request-rendered');
  const popupPromise=page.waitForEvent('popup');await card.getByRole('link',{name:'Details',exact:true}).click();
  const popup=await popupPromise;await popup.waitForLoadState();assert.equal(await popup.title(),'Synthetic docs');await popup.close();
  assert.equal(await draft.inputValue(),option,'link navigation does not select/change an answer');
  const batch=page.locator('[data-request-id="question-batch"]');
  const composer=page.locator('.cv-composer');
  const messageDraft=composer.getByRole('textbox',{name:'Message',exact:true});
  const tab=count=>composer.getByRole('button',{name:`Restore ${count} minimized ${count===1?'question':'questions'}`,exact:true});
  await messageDraft.fill('Unsent chat draft');
  const nextBatch=card.getByRole('button',{name:'Next batch'});
  const previousBatch=batch.getByRole('button',{name:'Previous batch'});
  assert.equal(await page.locator('.cv-answer-input').count(),1);
  await nextBatch.click();
  await batch.getByRole('textbox',{name:'Answer: First follow-up',exact:true}).fill('Unsent batch answer');
  await batch.locator('textarea').press('Enter');
  const second=batch.getByRole('textbox',{name:'Answer: Second follow-up'});
  await second.fill('Second draft');
  await previousBatch.click();
  assert.equal(await draft.inputValue(),option);
  assert.equal(await composer.locator('.cv-request-tab').count(),0);
  const minimize=card.getByRole('button',{name:'Minimize request',exact:true});
  await minimize.focus();await page.keyboard.press('Enter');
  await card.waitFor({state:'detached'});await tab(1).waitFor();
  await page.waitForFunction(()=>document.activeElement?.classList.contains('cv-request-tab'));
  await batch.getByRole('button',{name:'Minimize request',exact:true}).click();
  await batch.waitFor({state:'detached'});await tab(3).waitFor();
  assert.equal(await composer.locator('.cv-request-tab').count(),1);
  assert.equal(await tab(3).innerText(),'3');
  await page.setViewportSize({width:390,height:720});
  const backdrop=page.getByRole('button',{name:'Close navigation',exact:true});
  await backdrop.click({position:{x:350,y:350}});
  await backdrop.waitFor({state:'detached'});
  await page.waitForFunction(()=>{
    const tab=document.querySelector('.cv-request-tab');
    if(!tab)return false;
    const t=tab.getBoundingClientRect(), c=tab.parentElement.getBoundingClientRect();
    const gap=c.top+tab.parentElement.clientTop-t.bottom;
    return t.left>=0&&t.right<=innerWidth&&c.right-t.right>=8&&c.right-t.right<=20&&gap>=6&&gap<=8;
  });
  await tab(3).click({trial:true});
  await tab(3).focus();await page.keyboard.press('Space');
  await tab(3).waitFor({state:'detached'});
  await page.waitForFunction(()=>document.activeElement?.id==='markdown-question');
  await draft.waitFor();assert.equal(await draft.inputValue(),option);
  await nextBatch.click();
  assert.equal(await second.inputValue(),'Second draft');
  await batch.getByRole('button',{name:/^Question 2 of 2:/}).press('ArrowLeft');
  assert.equal(await batch.getByRole('textbox',{name:'Answer: First follow-up',exact:true}).inputValue(),'Unsent batch answer');
  assert.equal(await messageDraft.inputValue(),'Unsent chat draft');
  assert.equal(await composer.locator('.cv-request-tab').count(),0);

  await batch.getByRole('button',{name:'Minimize request',exact:true}).click();
  const grip=composer.getByRole('button',{name:'Composer height',exact:true});
  await grip.press('ArrowUp');
  const autoSize=composer.getByRole('button',{name:'Auto size',exact:true});
  await autoSize.waitFor();
  await messageDraft.fill('/');
  const commands=composer.getByRole('listbox',{name:'Commands'});
  await commands.waitFor();
  const [tabBox,menuBox,gripBox,autoBox]=await Promise.all([
    tab(2).boundingBox(),commands.boundingBox(),grip.boundingBox(),autoSize.boundingBox()
  ]);
  assert(tabBox&&menuBox&&gripBox&&autoBox);
  assert(menuBox.y+menuBox.height<=tabBox.y,'command menu clears the tab');
  assert(tabBox.y+tabBox.height<=gripBox.y,'tab clears the resize grip');
  assert(autoBox.x+autoBox.width<=tabBox.x,'auto-size control clears the tab');
  await grip.click({trial:true});
  await autoSize.click({trial:true});
  await tab(2).click();
  await batch.waitFor();
  await previousBatch.click();
  assert.equal(await messageDraft.inputValue(),'/','restoring does not consume a command draft');
  await messageDraft.fill('Unsent chat draft');
  await card.getByRole('button',{name:'Plain option',exact:true}).focus();await page.keyboard.press('Enter');
  await page.waitForFunction(()=>document.querySelector('.cv-answer-input')?.value==='Plain option');
  await draft.fill('Custom **literal** answer');
  const sent=page.waitForRequest(r=>r.method()==='POST'&&r.url().endsWith('/agents/atlas/priority'));
  await card.getByRole('button',{name:'Submit answer',exact:true}).click();
  const body=(await sent).postDataJSON();assert.equal(body.callback_id,'markdown-question');assert.equal(body.payload,'Custom **literal** answer');
  await page.waitForFunction(()=>!document.querySelector('[data-request-id="markdown-question"] .cv-answer-input'));
  await batch.waitFor();
  assert.equal(await batch.locator('textarea').inputValue(),'Unsent batch answer');
  assert.equal(await page.locator('.cv-answer-input').count(),1);
  const state=await (await ctx.request.get(new URL('/__test/state',base).href)).json();
  assert.equal(state.inbox.atlas[0].callback_id,'markdown-question');
  await batch.getByRole('button',{name:/^Question 2 of 2:/}).click();
  await batch.getByRole('button',{name:'One',exact:true}).press('ArrowDown');
  assert.equal(await batch.getByRole('button',{name:'Two',exact:true}).evaluate(el=>document.activeElement===el),true);
  await page.keyboard.press('Enter');
  assert.equal(await second.inputValue(),'Two');
  await second.press('Enter');
  await batch.getByRole('button',{name:'One',exact:true}).click();
  assert.equal(await second.inputValue(),'One');
  const pending=await (await ctx.request.get(new URL('/__test/state',base).href)).json();
  assert(pending.callbacks.some(c=>c.id==='question-batch'),'editing a complete batch leaves it pending');
  const batched=page.waitForRequest(r=>r.method()==='POST'&&r.url().endsWith('/agents/atlas/priority'));
  await batch.getByRole('button',{name:'Submit answers',exact:true}).click();
  const response=(await batched).postDataJSON();
  assert.equal(response.callback_id,'question-batch');
  assert.deepEqual(JSON.parse(response.payload),[
    {question:'First follow-up',answer:'Unsent batch answer'},
    {question:'Second follow-up',answer:'One'},
  ]);
  await batch.waitFor({state:'detached'});
  receipt.payload=body.payload;receipt.errors=errors;assert.deepEqual(errors,[]);
 }catch(e){receipt.failure=e.message;await capture('request-failure');throw e;}finally{if(out)await fs.writeFile(path.join(out,'request-markdown.json'),JSON.stringify(receipt,null,2));await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
