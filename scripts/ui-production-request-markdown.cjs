'use strict';
// Real compiled App + deterministic loopback REST/SSE, not a live runtime/provider.
const assert=require('node:assert/strict'),fs=require('node:fs/promises'),path=require('node:path');
const {chromium}=require('playwright-core');
const base=new URL(process.env.UI_PRODUCTION_URL||'http://127.0.0.1:8174/');
assert(['127.0.0.1','localhost'].includes(base.hostname));
const prompt='Choose **bold** with `code`.\n\n- First\n- Second\n\n[Docs](https://example.com) [Unsafe](javascript:alert%281%29)\n\n<script>window.badMarkdown=1</script>';
const option='**Recommended** — use `safe`\n\n[Details](https://example.com)';
(async()=>{
 const browser=await chromium.launch({headless:true}),ctx=await browser.newContext({viewport:{width:1440,height:1000}});
 await ctx.routeWebSocket('**/ws',s=>{s.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));s.onMessage(()=>{});});
 await ctx.route('https://example.com/**',r=>r.fulfill({status:200,contentType:'text/html',body:'<title>Synthetic docs</title>'}));
 const page=await ctx.newPage(),errors=[],receipt={};page.on('pageerror',e=>errors.push(e.message));
 const out=process.env.UI_REQUEST_OUTPUT;if(out)await fs.mkdir(out,{recursive:true});
 const capture=async name=>{if(out)await page.screenshot({path:path.join(out,name+'.png')});};
 try{
  await ctx.request.post(new URL('/__test/control',base).href,{data:{reset:true,callbacks:[{id:'markdown-question',asker:{kind:'agent',id:'atlas'},created_at:3,question:prompt,options:[option,'Plain option']}]}});
  await page.goto(new URL('?ui-production=1',base).href);await page.locator('.ui-shell-agent-row').filter({hasText:'Atlas'}).first().click();await page.waitForTimeout(750);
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
  await card.getByRole('button',{name:'Minimize request',exact:true}).click();await card.getByRole('button',{name:'Restore request',exact:true}).waitFor();
  assert(!(await card.locator('.cv-minimized-question').textContent()).includes('**'));
  await card.getByRole('button',{name:'Restore request',exact:true}).click();await draft.waitFor();assert.equal(await draft.inputValue(),option);
  await card.getByRole('button',{name:'Plain option',exact:true}).focus();await page.keyboard.press('Enter');
  await page.waitForFunction(()=>document.querySelector('.cv-answer-input')?.value==='Plain option');
  await draft.fill('Custom **literal** answer');
  const sent=page.waitForRequest(r=>r.method()==='POST'&&r.url().endsWith('/agents/atlas/priority'));
  await card.getByRole('button',{name:'Submit answer',exact:true}).click();
  const body=(await sent).postDataJSON();assert.equal(body.callback_id,'markdown-question');assert.equal(body.payload,'Custom **literal** answer');
  await page.waitForFunction(()=>!document.querySelector('[data-request-id="markdown-question"] .cv-answer-input'));
  const state=await (await ctx.request.get(new URL('/__test/state',base).href)).json();
  assert.equal(state.inbox.atlas[0].callback_id,'markdown-question');
  receipt.payload=body.payload;receipt.errors=errors;assert.deepEqual(errors,[]);
 }catch(e){receipt.failure=e.message;await capture('request-failure');throw e;}finally{if(out)await fs.writeFile(path.join(out,'request-markdown.json'),JSON.stringify(receipt,null,2));await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
