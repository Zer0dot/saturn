// Release-compiled production App; controlled loopback REST/SSE, not runtime proof.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8152/');
assert.ok(['127.0.0.1', 'localhost'].includes(base.hostname), 'loopback fixture only');
const answer = '## Section labels\n\nKeep the labels short enough to scan.\n\n'
  + '- Use `Overview` for the opening section.\n- Keep the link to the [style guide](https://example.com/style).\n\n'
  + '> A quoted note.\n\n```text\nA code block\n```';
const questions = [
  { id: 'answered', question: 'What would you keep from the first draft?', status: 'fulfilled', response_payload: answer },
  { id: 'pending', question: 'A pending side question', status: 'pending' },
  { id: 'failed', question: 'A failed side question', status: 'failed', fail_reason: 'timeout' },
  { id: 'agent-ask', question: 'An agent-to-agent question', status: 'pending', agent: true },
].map((row, index) => ({ ...row, exchange_id: row.id, to_agent: `fork-${row.id}`,
  asker: { kind: row.agent ? 'agent' : 'user', id: row.agent ? 'juniper' : 'test-user' },
  created_at: index + 3, resolved_at: row.status === 'fulfilled' ? index + 3 : null }));
const near = (actual, expected, label) => assert.ok(Math.abs(actual - expected) < 0.1,
  `${label}: expected ${expected}, got ${actual}`);

(async () => {
  const browser = await chromium.launch({ headless: true,
    ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  const context = await browser.newContext({ viewport: { width: 1440, height: 1000 }, reducedMotion: 'reduce' });
  try {
    await context.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({ type: 'welcome', user_id: 'test-user', positions: [], users: [] }));
      socket.onMessage(() => {});
    });
    const responses = { 'GET /agents/atlas/asked-questions': { body: [...questions].reverse() } };
    for (const row of questions) responses[`GET /agents/${row.to_agent}/ask-exchange`] = { body: {
      exchange_id: row.id, root_callback_id: row.id, target_id: 'atlas', latest_fork_id: row.to_agent,
      promoted_agent_id: null, turns: [row],
    } };
    const response = await context.request.post(new URL('/__test/control', base).href,
      { data: { reset: true, responses, history: { atlas: [
        { seq: 1, role: 'user', content: 'Compare these two page layouts.', created_at: 1, from: 'user:test-user' },
        { seq: 2, role: 'assistant', content: answer, created_at: 2, from: 'atlas' },
      ], juniper: [] } } });
    assert.equal(response.status(), 200);
    const page = await context.newPage(), errors = [];
    page.on('pageerror', error => errors.push(error.message));
    const url = new URL(base); url.searchParams.set('ui-production', '1');
    await page.goto(url.href);
    await page.locator('.ui-shell-agent-row').filter({ hasText: 'Atlas' }).first().click();
    const card = page.locator('[data-exchange-id="answered"]');
    await card.locator('.cv-ask-answer p').first().waitFor({ state: 'attached' });
    await page.locator('[data-exchange-id="pending"] .cv-ask-pending').waitFor({ state: 'attached' });
    await page.locator('[data-exchange-id="failed"] .cv-ask-failure').waitFor({ state: 'attached' });
    await page.locator('.cv-ask-body .cv-ask-question').waitFor({ state: 'attached' });
    await page.evaluate(() => document.fonts.ready);
    await page.waitForFunction(() => getComputedStyle(document.querySelector('.cv-inline-ask')).borderRadius === '11px');

    async function verify(scale, label) {
      const metrics = await page.evaluate(() => {
        const read = selector => {
          const node = document.querySelector(selector); if (!node) throw Error(`Missing ${selector}`);
          const css = getComputedStyle(node);
          return { size: parseFloat(css.fontSize), line: parseFloat(css.lineHeight), family: css.fontFamily,
            weight: css.fontWeight, padding: css.padding, radius: css.borderRadius, background: css.backgroundColor };
        };
        const root = '[data-exchange-id="answered"]';
        return {
          prompt: read(`${root} .cv-ask-question`), prose: read(`${root} .cv-ask-answer p`),
          list: read(`${root} .cv-ask-answer li p`), quote: read(`${root} .cv-ask-answer .border-l-2 p`),
          code: read(`${root} .cv-ask-answer p code`), block: read(`${root} .cv-ask-answer pre code`),
          heading: read(`${root} .text-base.font-bold`), chatHeading: read('.cv-assistant .text-base.font-bold'),
          human: read('.cv-human .cv-markdown p'), assistant: read('.cv-assistant .cv-markdown p'),
          header: read(`${root} .cv-inline-ask-head strong`), note: read(`${root} .cv-ask-note`),
          action: read(`${root} .cv-ask-quiet`), card: read(root), answer: read(`${root} .cv-ask-answer`),
          pending: read('[data-exchange-id="pending"] .cv-ask-pending'),
          failure: read('[data-exchange-id="failed"] .cv-ask-failure'),
          agentAsk: read('.cv-ask-body .cv-ask-question'),
        };
      });
      for (const role of ['prompt', 'prose', 'list', 'quote', 'human', 'assistant']) {
        near(metrics[role].size, 14 * scale, `${label} ${role} size`);
        near(metrics[role].line, 14 * scale * 1.55, `${label} ${role} line height`);
        assert.equal(metrics[role].family, metrics.assistant.family, `${label} ${role} chat font`);
        assert.equal(metrics[role].weight, '400', `${label} ${role} regular weight`);
      }
      for (const role of ['code', 'block']) near(metrics[role].size, 13 * scale, `${label} ${role}`);
      near(metrics.heading.size, 16, `${label} heading retained`);
      assert.equal(metrics.heading.weight, '700', `${label} heading hierarchy`);
      assert.equal(metrics.heading.size, metrics.chatHeading.size, `${label} same Markdown heading role`);
      for (const [role, size] of Object.entries({ header: 12, note: 10, action: 10, pending: 11, failure: 11, agentAsk: 10.5 })) {
        near(metrics[role].size, size, `${label} unchanged ${role}`);
      }
      assert.equal(metrics.card.padding, '7px'); assert.equal(metrics.card.radius, '11px');
      assert.equal(metrics.card.background, 'rgb(21, 22, 23)');
      assert.equal(metrics.answer.padding, '12px 13px'); assert.equal(metrics.answer.radius, '8px');
      assert.equal(metrics.answer.background, 'rgb(29, 30, 29)');
      assert.deepEqual(await card.locator('.cv-ask-result-actions button').allTextContents(),
        ['Copy answer', 'Continue in new agent', 'Continue here', 'New question']);
      assert.equal(await card.locator('a').getAttribute('href'), 'https://example.com/style');
      assert.equal(await card.locator('a').getAttribute('rel'), 'noopener noreferrer');
      const overflow = await card.evaluate(node => node.scrollWidth > node.clientWidth + 1);
      assert.equal(overflow, false, `${label} no horizontal card overflow`);
      assert.deepEqual(errors, []);
      console.log(`PASS ${label}: prompt/prose=${14 * scale}px code=${13 * scale}px; heading/metadata/actions/chat isolated`);
    }
    await verify(1, 'default');
    await page.getByRole('button', { name: 'Open Settings', exact: true }).click();
    const settings = page.getByRole('dialog', { name: 'Settings', exact: true });
    await settings.getByRole('button', { name: 'General', exact: true }).click();
    const slider = settings.locator('#production-font-scale');
    await slider.fill('150');
    await page.waitForFunction(() => JSON.parse(localStorage.getItem('saturn_settings_ui'))?.font_scale === 1.5);
    await settings.getByRole('button', { name: 'Close Settings', exact: true }).click();
    await verify(1.5, '150% preference');
    await page.reload();
    await card.locator('.cv-ask-answer p').first().waitFor({ state: 'attached' });
    await page.locator('.cv-ask-body .cv-ask-question').waitFor({ state: 'attached' });
    await verify(1.5, '150% persisted reload');
    const collapse = card.getByRole('button', { name: 'Minimize side question', exact: true });
    await collapse.click(); await card.getByRole('button', { name: 'Expand side question', exact: true }).waitFor();
    assert.equal(await card.locator('.cv-ask-answer').count(), 0, 'collapse still removes body');
    await card.getByRole('button', { name: 'Expand side question', exact: true }).click();
    await card.locator('.cv-ask-answer').waitFor({ state: 'attached' });
    console.log('PASS unchanged collapse/expand');
  } finally { await context.close(); await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
