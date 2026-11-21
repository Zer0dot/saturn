// Compiled production client with controlled loopback REST/SSE, not runtime proof.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8154/');
assert.ok(['127.0.0.1', 'localhost'].includes(base.hostname), 'loopback only');
(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, reducedMotion: 'reduce' });
  try {
    await context.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({ type: 'welcome', user_id: 'test-user', positions: [], users: [] }));
      socket.onMessage(() => {});
    });
    const control = async data => assert.equal((await context.request.post(
      new URL('/__test/control', base).href, { data })).status(), 200);
    await control({ reset: true, history: { atlas: [
      { seq: 1, role: 'user', content: 'Check skill activity labels.', created_at: 1, from: 'user:test-user' },
    ], juniper: [] } });
    const page = await context.newPage(), errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.goto(new URL('?ui-production=1', base).href);
    await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().click();
    await page.locator('.cv-human').waitFor();
    const ordinary = { id: 'ordinary', to_agent: 'ordinary-fork', asker: { kind: 'agent', id: 'atlas' },
      question: 'skill:review-build', created_at: 2, resolved_at: 3, status: 'fulfilled', response_payload: 'A genuine answer' };
    const skill = { id: 'skill', to_agent: 'skill-fork', asker: { kind: 'agent', id: 'atlas' },
      question: 'skill:review-build', skill_name: 'review-build', created_at: 4, status: 'pending' };
    const userSkill = { ...skill, id: 'user-skill', to_agent: 'user-skill-fork',
      asker: { kind: 'user', id: 'test-user' } };
    const userAsk = { ...ordinary, id: 'user-ask', to_agent: 'user-ask-fork',
      asker: { kind: 'user', id: 'test-user' } };
    const exchangeFetches = [];
    page.on('request', request => {
      if (request.url().includes('/ask-exchange')) exchangeFetches.push(request.url());
    });
    const responses = rows => ({ 'GET /agents/atlas/asked-questions': { body: rows } });
    await control({ responses: responses([skill, userSkill, ordinary, userAsk]), events: [{ name: 'skill.invoked', data: {
      type: 'skill_invoked', caller_id: 'atlas', skill_name: 'review-build', ephemeral: true, fork_id: skill.to_agent,
    } }] });
    const summaries = page.locator('.cv-activity-event summary, .cv-activity:not(:has(.cv-activity-event)) > summary');
    const used = summaries.filter({ hasText: /^Used review-build$/ });
    await used.first().waitFor({ state: 'attached' });
    await page.waitForFunction(() => [...document.querySelectorAll('.cv-activity-event summary')]
      .filter(node => node.textContent === 'Used review-build').length === 2);
    assert.equal(await page.locator('.cv-ask-entry').count(), 1);
    assert.equal(await summaries.filter({ hasText: /^Atlas asked Atlas(?:…)?$/ }).count(), 1);
    assert.equal(await summaries.filter({ hasText: /^Atlas answered Atlas$/ }).count(), 1);
    skill.status = 'fulfilled'; skill.response_payload = 'Skill result retained'; skill.resolved_at = 5;
    Object.assign(userSkill, { status: 'fulfilled', response_payload: 'User skill result retained', resolved_at: 5 });
    await control({ responses: responses([skill, userSkill, ordinary, userAsk]), events: [{ name: 'callback.fulfilled', data: {
      type: 'callback_fulfilled', id: skill.id, response: skill.response_payload, options: [],
    } }, { name: 'callback.fulfilled', data: {
      type: 'callback_fulfilled', id: userSkill.id, response: userSkill.response_payload, options: [],
    } }] });
    await page.waitForFunction(() => [...document.querySelectorAll('.cv-activity-event summary')]
      .filter(node => node.textContent === 'Used review-build').length === 4);
    assert.equal(await page.locator('[aria-label="Skill · review-build · Completed"]').first().textContent(),
      'Skill · review-build · CompletedSkill result retained');
    await page.reload();
    await used.first().waitFor({ state: 'attached' });
    await page.waitForFunction(() => [...document.querySelectorAll('.cv-activity-event summary')]
      .filter(node => node.textContent === 'Used review-build').length === 4);
    assert.equal(await used.count(), 4, 'REST hydration preserves both skill labels');
    assert.equal(await summaries.filter({ hasText: /^Atlas asked Atlas(?:…)?$/ }).count(), 1);
    assert.equal(await summaries.filter({ hasText: /^Atlas answered Atlas$/ }).count(), 1);
    assert.equal(await page.locator('.cv-ask-entry').count(), 1);
    assert.ok(!exchangeFetches.some(url => /(?:skill-fork|user-skill-fork)/.test(url)),
      'skill rows must never fetch Ask exchanges');
    assert.deepEqual(errors, []);
    console.log('PASS live skill start/result labels, retained result, REST reload, genuine self-ask unchanged, no browser errors');
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
