'use strict';
// Durable compiled-UI acceptance for the next16 management/Loadout batch.
//
// Issues covered on the real compiled client, real router and real dispatcher,
// with only the model provider scripted:
//   #410 local intentional name/prompt saves, Enter near Confirm, multiline body,
//        existing #389 dirty guard (blocked close/switch, Keep editing, explicit
//        Discard and continue) -- no page.goto/reload draft-retention claim.
//   #396/#426 same-place confirmation: one label fade on arming, stable through
//        the 1000 ms admission gate, one action, Escape/blur cancel, reduced motion.
//   #425 termination uses shared auto-dismiss toasts, including overlapping notices.
//   #409 two open windows on one runtime: committed configuration sync (name,
//        prompt, model, effort, skill membership/edits, integration membership),
//        local draft preserved and not propagated, reload consistency.
//   #407 mixed failed/healthy/running eligibility, one activation, exactly one
//        retry POST per eligible agent, partial failure continues the batch.
//   #314 full human edit/save/readback/use of the canonical Scout-owned fixture.
// Supplemental: #303 revival numbering, #335 case-insensitive admission.
//   #308 discovery is covered by the durable runtime tool-dispatch suites; this
//   module deliberately adds no UI or provider search fixture.
//
// Boundary: this is product behaviour evidence for a real local router +
// dispatcher host. It does not launch the selfhost launcher, does not exercise
// the agent tool namespace, and is not managed-VM isolation evidence.
//
// Wiring (root core-8 only):
//   runNext16Management({page, context, api, check, until, agent, output, awaitProcessed})
// Optional: apiOk, providerRequestLog (absolute JSONL path) | providerRequests,
// skillFixture {name}, sendToAgent. Everything else falls back internally.
// #314 provider-input proof is MANDATORY: without a readable request log the
// check fails closed with code HARNESS_UNAVAILABLE (fork history alone is
// supplementary and never makes the final check green).
// Cleanup: await cleanupNext16Management({page, context}, created) in finally;
// ctx.created is also attached to thrown setup errors as error.created.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const CONFIRM_ARM_MS = 1000;
const CONFIRM_READY_FLOOR_MS = 990;
const SKILL_FIXTURE_DEFAULT = 'ui-next16-generated';
// Provider 044387a recognises the canonical System seed
// `[SKILL EXECUTION: ui-next16-generated]` plus `UI314-REWRITTEN-BODY.`; the
// edited body must not inject unrelated marker lines.
const REWRITTEN_BODY = 'UI314-REWRITTEN-BODY. Human rewrite of the full skill body.\nSecond line survives.';

const MARKERS = Object.freeze({
  // Provider-canonical strings delivered by scripts/ui-runtime-provider (6f).
  failed: 'next16 management failed.',
  failedA: 'next16 management failed:ui407a.',
  failedB: 'next16 management failed:ui407b.',
  failedC: 'next16 management failed:ui407c.',
  failedD: 'next16 management failed:ui407d.',
  healthy: 'next16 management healthy',
  running: 'next16 management running',
  reconnecting: 'next16 management reconnecting',
});

function confirmArmedAt(elapsedMs) {
  return Number(elapsedMs) >= CONFIRM_ARM_MS;
}

function sleep(ms) {
  return new Promise(resolve => setTimeout(resolve, ms));
}

async function defaultUntil(read, predicate, label, timeoutMs = 25000) {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    last = await read();
    if (predicate(last)) return last;
    await sleep(100);
  }
  throw new Error(`timed out waiting for ${label}; last=${JSON.stringify(last)}`);
}

function readRequestLog(file) {
  try {
    return fs.readFileSync(file, 'utf8');
  } catch {
    return '';
  }
}

async function runNext16Management(input = {}) {
  const {page, context, output} = input;
  assert(page && context, 'runNext16Management requires {page, context}');
  const until = input.until || defaultUntil;
  const check = input.check || (async (label, fn) => { await fn(); });
  const outputDir = output || '/tmp/next16-management';
  fs.mkdirSync(outputDir, {recursive: true});

  const base = new URL(page.url());
  const api = input.api || input.apiOk || (async (method, endpoint, data) => {
    const response = await context.request.fetch(new URL('/api/v1/' + endpoint, base).href, {
      method, data, headers: {Origin: base.origin},
    });
    const text = await response.text();
    if (!response.ok()) throw new Error(`${method} ${endpoint}: ${response.status()} ${text}`);
    return text ? JSON.parse(text) : null;
  });
  const apiStatus = async (method, endpoint, data) => {
    const response = await context.request.fetch(new URL('/api/v1/' + endpoint, base).href, {
      method, data, headers: {Origin: base.origin},
    });
    return {status: response.status(), body: await response.text()};
  };

  const shots = [];
  const created = [];
  // Module-owned fixtures (never the seeded scout skill / host association).
  const ownedFixtures = {skills: [], integrations: [], problems: []};
  const observations = [];
  const skillFixture = {
    name: (input.skillFixture && input.skillFixture.name) || SKILL_FIXTURE_DEFAULT,
    owner: input.skillFixture && input.skillFixture.owner,
    host: input.skillFixture && input.skillFixture.host,
  };
  const providerRequests = typeof input.providerRequestLog === 'string'
    ? () => readRequestLog(input.providerRequestLog)
    : (typeof input.providerRequests === 'function' ? input.providerRequests : null);

  async function shot(name) {
    const file = path.join(outputDir, `next16-management-${name}.png`);
    try {
      await page.screenshot({path: file});
      shots.push(file);
    } catch (error) {
      shots.push({name, error: String(error && error.message || error)});
    }
  }

  // ---- app surface -------------------------------------------------------
  function appUrl() {
    const url = new URL(page.url());
    url.searchParams.set('ui-production', '1');
    url.hash = '';
    return url;
  }
  async function surface(target = page) {
    await target.locator('[data-production-ui="opt-in"]').first().waitFor({state: 'visible', timeout: 60000});
    if (target === page && !restoreAgentId) {
      const current = await page.locator('.cv-transcript').getAttribute('id').catch(() => null);
      const match = /^production-history-(.+)$/.exec(current || '');
      if (match) restoreAgentId = match[1];
    }
  }
  const drawer = (target = page) => target.locator('aside.ui-shell-loadout');
  const field = (target, suffix, id) => (id
    ? target.locator(`[id="production-loadout-${id}${suffix}"], [id="production-loadout${suffix}"]`).first()
    : target.locator(`[id^="production-loadout"][id$="${suffix}"]`).first());
  const instructionsEditor = (target, id) => target.locator('.ui-editor')
    .filter({has: field(target, '-instructions', id)}).first();

  async function openAgent(target, id) {
    await target.locator(`.ui-shell-agent-row[data-agent-id="${id}"]`).first().click();
    await until(() => target.locator('.cv-transcript').getAttribute('id'),
      value => value === `production-history-${id}`, `agent ${id} selected in-app`);
  }
  async function openLoadout(target, id) {
    if (await drawer(target).getAttribute('data-open') !== 'true') {
      await target.getByRole('button', {name: 'Open Loadout', exact: true}).click();
    }
    await until(() => drawer(target).getAttribute('data-open'), value => value === 'true', 'Loadout open');
    await field(target, '-name', id).waitFor({state: 'visible'});
  }
  async function closeLoadout(target, timeout) {
    await drawer(target).getByRole('button', {name: 'Close Loadout', exact: true})
      .click(timeout ? {timeout} : undefined);
  }
  const settingsDialog = (target = page) => target.locator('#settings-lane-dialog');
  async function openSettings(target = page) {
    if (!await settingsDialog(target).count()) {
      await target.getByRole('button', {name: 'Open Settings', exact: true}).click();
    }
    await settingsDialog(target).waitFor({state: 'visible'});
  }
  async function openCategory(target = page, name = 'Manage agents') {
    const select = settingsDialog(target).locator('#settings-category');
    // Desktop renders a narrow <select> that CSS hides; only use it when visible.
    if (await select.count() && await select.isVisible()) {
      await select.selectOption({label: name}).catch(() => select.selectOption(name));
    } else {
      await settingsDialog(target).getByRole('button', {name, exact: true}).first().click();
    }
    await settingsDialog(target).getByRole('heading', {name, exact: true}).first().waitFor();
  }
  async function openManagement(target = page) {
    await openSettings(target);
    await openCategory(target, 'Manage agents');
    await target.locator('#settings-agent-management').waitFor({state: 'visible'});
  }
  let restoreAgentId = (input.agent && input.agent.id) || null;
  // Source-derived guard: `production/shortcuts.rs::escape_intent` maps a bare
  // Escape to CloseLoadout when the Loadout is open, to NewChat when an agent is
  // selected, and to Settings otherwise. Teardown therefore must not dispatch any
  // key event at all: with no overlay left open the same Escape opens Settings and
  // blocks the host-agent restore. Any teardown key press is a defect, recorded.
  let inTeardown = false;
  const teardownKeyPresses = [];
  async function pressKey(key) {
    if (inTeardown) teardownKeyPresses.push(key);
    await page.keyboard.press(key);
  }
  async function restoreUi(problems = null) {
    const record = message => { if (problems) problems.push(message); };
    inTeardown = true;
    try {
    // A dirty guard blocks both close and switch: take the explicit consent path
    // so teardown cannot leave the next case stuck behind a retained draft.
    // Every action here is bounded, so a blocked overlay fails fast and visibly
    // instead of spending a full default timeout per attempt.
    for (let attempt = 0; attempt < 4; attempt += 1) {
      const discard = page.getByRole('button', {name: 'Discard and continue', exact: true}).first();
      if (await discard.count() && await discard.isVisible()) {
        // `can_discard()` disables this control; clicking a disabled button would
        // stall on actionability, so record the real cause and stop instead.
        if (!await discard.isEnabled()) {
          record('discard consent control is disabled; retained draft cannot be cleared in teardown');
          break;
        }
        await discard.click({timeout: 4000}).catch(error => record(`discard: ${error.message}`));
        await page.waitForTimeout(120);
        continue;
      }
      // A retained modal <dialog> (for example the shared editor) intercepts the
      // Settings close affordance, so dismiss it first and record any failure.
      const modalDialog = page.locator('#production-shared-editor-dialog');
      if (await modalDialog.count()) {
        await modalDialog.getByRole('button', {name: /^Close /}).first()
          .click({timeout: 4000}).catch(error => record(`close shared editor: ${error.message}`));
        await modalDialog.waitFor({state: 'detached', timeout: 4000})
          .catch(error => record(`close shared editor: ${error.message}`));
      }
      const settingsOpen = await settingsDialog(page).count();
      const drawerOpen = await drawer(page).getAttribute('data-open') === 'true';
      if (!settingsOpen && !drawerOpen) break;
      if (settingsOpen) {
        await closeSettings(page, 4000).catch(error => record(`close settings: ${error.message}`));
      } else {
        await closeLoadout(page, 4000).catch(error => record(`close loadout: ${error.message}`));
      }
    }
    // Never press Escape here: with no overlay open the app maps Escape to
    // "open Settings", which would leave a modal that blocks every later case.
    if (restoreAgentId) {
      const row = page.locator(`.ui-shell-agent-row[data-agent-id="${restoreAgentId}"]`).first();
      if (!await row.count()) {
        record(`restore host agent ${restoreAgentId}: row missing`);
      } else {
        await row.click().catch(error => record(`restore host agent: ${error.message}`));
        await until(() => page.locator('.cv-transcript').getAttribute('id'),
          value => value === `production-history-${restoreAgentId}`, 'host agent selection restored')
          .catch(error => record(`restore host agent: ${error.message}`));
      }
    }
    // A management batch leaves a pointer-interactive status region. Once Settings
    // closes it renders as the fixed bottom-right overlay that intercepted the apply
    // control in CI, so clear it here through the product control —
    // bounded, and recorded if it will not settle, rather than skipped silently and
    // blamed on whichever case runs next.
    {
      const status = managementStatus(page);
      if (await status.count()) {
        const dismiss = status.getByRole('button', {name: 'Dismiss management status', exact: true}).first();
        if (!await dismiss.isEnabled({timeout: 4000}).catch(() => false)) {
          record('management status region is not settled; it cannot be dismissed in teardown');
        } else {
          await dismiss.click({timeout: 4000})
            .catch(error => record(`dismiss management status: ${error.message}`));
          await status.first().waitFor({state: 'detached', timeout: 4000})
            .catch(error => record(`dismiss management status: ${error.message}`));
        }
      }
    }
    if (await settingsDialog(page).count()) record('settings dialog still open after teardown');
    if (await drawer(page).getAttribute('data-open') === 'true') record('loadout drawer still open after teardown');
    } finally {
      inTeardown = false;
      if (teardownKeyPresses.length) {
        record(`teardown dispatched key presses (${teardownKeyPresses.join(', ')}); a bare Escape opens Settings`);
      }
    }
  }

  // Root `check` swallows a case error and continues, so every case owns a
  // finally that terminates the agents it created and restores overlay/nav.
  async function runCase(label, fn) {
    const before = created.length;
    let caseError = null;
    try {
      await check(label, fn);
    } catch (error) {
      caseError = error;
    }
    // Teardown always runs; it must never replace the case's own failure, so the
    // first failure is what the artifact records and teardown adds detail to it.
    const problems = [];
    for (const id of created.slice(before)) await terminate(id);
    await restoreUi(problems);
    if (caseError) {
      if (problems.length) caseError.teardownProblems = problems;
      throw caseError;
    }
    if (problems.length) {
      const teardownError = new Error(`case teardown problems (${label}): ${problems.join('; ')}`);
      teardownError.created = [...created];
      throw teardownError;
    }
  }

  async function closeSettings(target = page, timeout) {
    await settingsDialog(target).getByRole('button', {name: 'Close Settings', exact: true})
      .click(timeout ? {timeout} : undefined);
    await settingsDialog(target).waitFor({state: 'detached'});
  }

  // ---- request recording -------------------------------------------------
  function recordRequests(target = page) {
    const entries = [];
    const listener = request => {
      let body = null;
      try { body = request.postDataJSON(); } catch { body = request.postData(); }
      entries.push({
        method: request.method(),
        path: new URL(request.url()).pathname,
        body,
        at: Date.now(),
      });
    };
    target.on('request', listener);
    return {entries, stop: () => target.off('request', listener)};
  }
  const writesMatching = (recorder, pattern) => recorder.entries
    .filter(entry => ['POST', 'PUT', 'PATCH', 'DELETE'].includes(entry.method) && pattern.test(entry.path));
  const writesTo = (recorder, path) => recorder.entries
    .filter(entry => ['POST', 'PUT', 'PATCH', 'DELETE'].includes(entry.method) && entry.path === path);

  // ---- management status overlay -----------------------------------------
  // Outside the embedded view the status region is pointer-interactive:
  // assets/ui-shell.css ships `.production-management-feedback[data-inline=false]`
  // as position:fixed;bottom:1rem;right:1rem;z-index:70. A batch left by an earlier
  // case therefore covers the bottom-right corner, and an editor whose action list
  // grows can slide its primary control into that corner. The overlay is cleared
  // through the product's own Dismiss control: suppressing or hiding it any other
  // way would mask a genuine regression instead of proving one absent.
  const managementStatus = target => target.locator('.production-management-feedback');
  async function clearManagementStatus(target, label) {
    const status = managementStatus(target);
    if (!(await status.count())) return;
    const dismiss = status.getByRole('button', {name: 'Dismiss management status', exact: true});
    // Every wait here is bounded per wait: the settlement poll is capped at 4 s and the
    // probe, click and detached waits each carry `timeout: 4000`. The helper as a whole is
    // not an end-to-end 4 s guarantee, and the local deadline is used because this poll
    // must not depend on the injected `until` budget (15-25 s) to hold its own bound.
    const settleBy = Date.now() + 4000;
    let settled = false;
    while (Date.now() < settleBy) {
      if (await dismiss.first().isEnabled({timeout: 4000}).catch(() => false)) {
        settled = true;
        break;
      }
      await sleep(100);
    }
    assert(settled, `management status is settled before dismissal (${label})`);
    await dismiss.first().click({timeout: 4000});
    await status.first().waitFor({state: 'detached', timeout: 4000});
    assert.equal(await status.count(), 0,
      `management status is detached after dismissal (${label})`);
  }
  // The control must receive the pointer at its own centre: the failure mode this
  // rules out is an overlay in front of a click that a Locator would silently retry.
  async function assertUnobstructed(locator, label) {
    const probe = await locator.evaluate(node => {
      const rect = node.getBoundingClientRect();
      const x = rect.x + rect.width / 2;
      const y = rect.y + rect.height / 2;
      const hit = document.elementFromPoint(x, y);
      return {
        rect: {x: rect.x, y: rect.y, width: rect.width, height: rect.height},
        point: {x, y},
        viewport: {width: window.innerWidth, height: window.innerHeight},
        hit: hit ? `${hit.tagName}.${hit.className}` : null,
        inside: !!hit && node.contains(hit),
      };
    });
    // A centre point outside the viewport hits nothing at all, which is a geometry
    // precondition rather than evidence about what covers the control.
    const {rect, point, viewport} = probe;
    assert(rect.width > 0 && rect.height > 0, `${label} has a box, saw ${JSON.stringify(rect)}`);
    assert(point.x >= 0 && point.y >= 0 && point.x <= viewport.width && point.y <= viewport.height,
      `${label} centre ${JSON.stringify(point)} is inside viewport ${JSON.stringify(viewport)}`);
    assert(probe.inside, `${label} receives the pointer at its centre, saw ${probe.hit}`);
  }

  async function startConfirmTrace(button) {
    await button.evaluate(node => {
      const trace = {samples: [], clickedAtMs: null, armedAtMs: null, readyAtMs: null, stopped: false};
      const started = performance.now();
      node.__confirmTrace = trace;
      node.addEventListener('click', () => { trace.clickedAtMs = performance.now() - started; },
        {once: true, capture: true});
      const sample = () => {
        const atMs = performance.now() - started;
        const armed = node.getAttribute('data-confirm-armed') === 'true';
        const ready = node.getAttribute('data-confirm-ready') === 'true';
        if (armed && trace.armedAtMs === null) trace.armedAtMs = atMs;
        if (ready && trace.readyAtMs === null) trace.readyAtMs = atMs;
        const label = node.querySelector('.ui-inline-confirm-label');
        const original = label.children[0];
        const confirm = label.children[1];
        const rect = node.getBoundingClientRect();
        trace.samples.push({atMs, armed, ready,
          wrapperOpacity: Number(getComputedStyle(label).opacity),
          originalOpacity: Number(getComputedStyle(original).opacity),
          confirmOpacity: Number(getComputedStyle(confirm).opacity),
          transitionDuration: getComputedStyle(confirm).transitionDuration,
          rect: {x: rect.x, y: rect.y, width: rect.width, height: rect.height}});
      };
      const observer = new MutationObserver(() => {
        const atMs = performance.now() - started;
        if (node.getAttribute('data-confirm-armed') === 'true' && trace.armedAtMs === null) trace.armedAtMs = atMs;
        if (node.getAttribute('data-confirm-ready') === 'true' && trace.readyAtMs === null) trace.readyAtMs = atMs;
      });
      observer.observe(node, {attributes: true, attributeFilter: ['data-confirm-armed', 'data-confirm-ready']});
      sample();
      function frame() {
        if (!trace.stopped && node.isConnected && performance.now() - started < 1800) {
          sample();
          requestAnimationFrame(frame);
        } else observer.disconnect();
      }
      requestAnimationFrame(frame);
    });
  }
  async function readConfirmTrace(button, stop = false) {
    return button.evaluate((node, stop) => {
      const trace = node.__confirmTrace;
      if (stop) trace.stopped = true;
      return trace;
    }, stop);
  }

  // ---- fixtures ----------------------------------------------------------
  async function newAgent(title) {
    const body = await api('POST', 'agents', {title});
    assert(body && body.id, 'agent creation returned an id');
    created.push(body.id);
    return body.id;
  }
  async function terminate(id) {
    if (!id) return;
    await api('POST', `agents/${id}/terminate`, {}).catch(() => {});
  }
  async function agentStatus(id) {
    return (await api('GET', `agents/${id}`)).status;
  }
  const textOf = row => (typeof row.content === 'string' ? row.content
    : (Array.isArray(row.content) ? row.content : [row.content])
      .map(part => part && (part.Text || part.text || '')).join('\n'));

  let result = null;
  let primaryError = null;
  try {
    // ---------------------------------------------------------------- #410
    await runCase('management #410 local name commit is explicit, Enter-efficient and never autosaves', async () => {
      const id = await newAgent('UI410 local commits');
      await surface();
      await openAgent(page, id);
      await openLoadout(page, id);
      const name = field(page, '-name', id);
      const recorder = recordRequests();
      try {
        await name.fill('UI410 typed name');
        await sleep(400);
        assert.equal(writesMatching(recorder, new RegExp(`/agents/${id}$`)).length, 0,
          'typing a name must not PUT the agent');
        await shot('410-name-typed-not-saved');
        await drawer(page).getByRole('button', {name: 'Save name', exact: true}).click();
        await until(() => writesMatching(recorder, new RegExp(`/agents/${id}$`)),
          list => list.length === 1, 'one PUT for the pointer Save name');
        await until(() => api('GET', `agents/${id}`), row => row.title === 'UI410 typed name',
          'committed name readable from the API after the write');
        assert.equal(await name.inputValue(), 'UI410 typed name');
        await name.fill('UI410 enter name');
        await name.press('Enter');
        await until(() => writesMatching(recorder, new RegExp(`/agents/${id}$`)),
          list => list.length === 2, 'one PUT for the Enter commit');
        await until(() => api('GET', `agents/${id}`), row => row.title === 'UI410 enter name',
          'Enter commit readable from the API');
        await shot('410-name-saved');
      } finally { recorder.stop(); }
      await terminate(id);
    });

    await runCase('management #410 instruction body keeps newlines and commits only on the local Apply', async () => {
      const id = await newAgent('UI410 instructions');
      await openAgent(page, id);
      await openLoadout(page, id);
      const area = field(page, '-instructions', id);
      const editor = instructionsEditor(page, id);
      const recorder = recordRequests();
      try {
        await area.click();
        await area.press('Control+a');
        await page.keyboard.type('UI410 first line');
        await pressKey('Enter');
        await page.keyboard.type('UI410 second line');
        const typed = await area.inputValue();
        assert(typed.includes('\n'), `Enter must insert a newline, saw ${JSON.stringify(typed)}`);
        assert(typed.includes('UI410 second line'));
        await sleep(300);
        assert.equal(writesMatching(recorder, new RegExp(`/agents/${id}$`)).length, 0,
          'editing the body must not autosave');
        await shot('410-instructions-multiline-draft');
        await editor.getByRole('button', {name: 'Apply', exact: true}).click();
        await until(() => writesMatching(recorder, new RegExp(`/agents/${id}$`)),
          list => list.length === 1, 'one PUT for the instruction Apply');
        const saved = await until(() => api('GET', `agents/${id}`),
          row => row.system_prompt === typed, 'guidance commit readable from the API');
        assert(saved.system_prompt.includes('\n'), 'saved body retains the newline');
        await until(() => area.inputValue(), value => value === saved.system_prompt,
          'editor shows the committed body after settling');

        // Keyboard path: the focused Apply must commit too (same local action).
        await area.click();
        await area.press('Control+a');
        await page.keyboard.type('UI410 keyboard apply body');
        const applyButton = editor.getByRole('button', {name: 'Apply', exact: true});
        await applyButton.focus();
        await pressKey('Enter');
        await until(() => writesMatching(recorder, new RegExp(`/agents/${id}$`)),
          list => list.length === 2, 'Enter on the focused Apply commits once');
        await until(() => api('GET', `agents/${id}`), row => row.system_prompt === 'UI410 keyboard apply body',
          'keyboard Apply persisted the body');
        await shot('410-keyboard-apply');
      } finally { recorder.stop(); }
      await terminate(id);
    });

    await runCase('management #410 failed commit retains the draft and reports it without a modal', async () => {
      const id = await newAgent('UI410 failed commit');
      await openAgent(page, id);
      await openLoadout(page, id);
      const area = field(page, '-instructions', id);
      const editor = instructionsEditor(page, id);
      const handler = route => route.fulfill({
        status: 500,
        contentType: 'application/json',
        body: JSON.stringify({error: 'injected_failure', message: 'injected UI410 commit failure'}),
      });
      await page.route(`**/api/v1/agents/${id}`, handler);
      try {
        await area.click();
        await area.press('Control+a');
        await page.keyboard.type('UI410 failed body');
        await editor.getByRole('button', {name: 'Apply', exact: true}).click();
        await until(() => editor.innerText(), text => /fail|error|retry|could not/i.test(text),
          'failed commit surfaced inline');
        assert.equal(await area.inputValue(), 'UI410 failed body', 'draft retained after failure');
        assert.equal(await page.locator('#production-management-results').count(), 0);
        await shot('410-failed-commit-retains-draft');
      } finally {
        await page.unroute(`**/api/v1/agents/${id}`, handler);
      }
      await terminate(id);
    });

    await runCase('management #410 existing dirty guard blocks close and switch, Keep editing retains, Discard continues', async () => {
      const id = await newAgent('UI410 guard');
      const other = await newAgent('UI410 guard other');
      await openAgent(page, id);
      await openLoadout(page, id);
      const area = field(page, '-instructions', id);
      const keep = () => page.getByRole('button', {name: 'Keep editing', exact: true}).first();
      const discard = () => page.getByRole('button', {name: 'Discard and continue', exact: true}).first();
      const recorder = recordRequests();
      try {
        await area.click();
        await area.press('Control+a');
        await page.keyboard.type('UI410 dirty draft');
        await closeLoadout(page);
        await keep().waitFor({state: 'visible'});
        assert.equal(await drawer(page).getAttribute('data-open'), 'true', 'dirty close is blocked');
        await shot('410-dirty-close-blocked');
        await keep().click();
        await keep().waitFor({state: 'detached'});
        assert.equal(await drawer(page).getAttribute('data-open'), 'true', 'Keep editing keeps Loadout open');
        assert.equal(await area.inputValue(), 'UI410 dirty draft', 'Keep editing retains the draft');

        await page.locator(`.ui-shell-agent-row[data-agent-id="${other}"]`).first().click();
        await keep().waitFor({state: 'visible'});
        assert.equal(await drawer(page).getAttribute('data-open'), 'true', 'dirty switch is blocked');
        await shot('410-dirty-switch-blocked');
        await keep().click();
        await keep().waitFor({state: 'detached'});
        assert.equal(await page.locator('.cv-transcript').getAttribute('id'), `production-history-${id}`,
          'Keep editing cancels the switch');
        assert.equal(await area.inputValue(), 'UI410 dirty draft');

        assert.equal(writesMatching(recorder, new RegExp(`/agents/${id}$`)).length, 0,
          'guarded navigation performs no write');

        await page.locator(`.ui-shell-agent-row[data-agent-id="${other}"]`).first().click();
        await discard().waitFor({state: 'visible'});
        await discard().click();
        await until(() => page.locator('.cv-transcript').getAttribute('id'),
          value => value === `production-history-${other}`, 'consented discard allows navigation');
        await shot('410-discarded-navigation');
        await openAgent(page, id);
        await openLoadout(page, id);
        // A never-set prompt serialises as null while the editor renders "", so
        // compare in the editor's own domain instead of failing on null vs empty.
        assert.equal(await field(page, '-instructions', id).inputValue(),
          (await api('GET', `agents/${id}`)).system_prompt ?? '',
          'discard cleared the local draft back to the committed body');
      } finally { recorder.stop(); }
      await terminate(id);
      await terminate(other);
    });

    // ---------------------------------------------------------------- #396
    await runCase('management #396/#426 confirm fades once and stays visible through the 1000 ms safety gate', async () => {
      const id = await newAgent('UI396 delayed confirm');
      const cancel = await newAgent('UI396 escape cancel');
      await openManagement();
      const row = page.locator(`#settings-agent-management [data-management-agent="${id}"]`);
      const button = row.locator('button.ui-inline-confirm').first();
      assert.equal(await row.getByRole('button', {name: 'Terminate', exact: true}).count(), 1,
        'existing row action is the in-place Terminate control');
      const recorder = recordRequests();
      const reducedMotion = await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches);
      await page.emulateMedia({reducedMotion: 'no-preference'});
      try {
        // A raw mouse click performs no scroll-into-view, so bring the row into the
        // viewport first and prove the pointer actually lands on this row's control.
        await button.scrollIntoViewIfNeeded();
        const box = await button.boundingBox();
        assert(box, 'Terminate button has a stable box');
        const cx = box.x + box.width / 2;
        const cy = box.y + box.height / 2;
        const hitRow = await page.evaluate(({x, y}) => {
          const node = document.elementFromPoint(x, y);
          const control = node && node.closest('button.ui-inline-confirm');
          const row = control && control.closest('[data-management-agent]');
          return control && row ? row.getAttribute('data-management-agent') : null;
        }, {x: cx, y: cy});
        assert.equal(hitRow, id,
          `pointer position hits this row's inline confirm control, hit ${JSON.stringify(hitRow)}`);
        const terminatePosts = () => writesMatching(recorder, new RegExp(`/agents/${id}/(terminate|delete)$`));
        await startConfirmTrace(button);
        const t0 = Date.now();
        await page.mouse.click(cx, cy);
        await page.mouse.click(cx, cy);
        assert(Date.now() - t0 < CONFIRM_ARM_MS, 'rapid second pointer activation landed inside the gate');
        await until(() => button.getAttribute('data-confirm-armed'), value => value === 'true',
          'first activation arms in place');
        assert.equal(terminatePosts().length, 0, 'first and rapid second activation must not act');
        assert.equal(await button.getAttribute('data-confirm-ready'), 'false', 'not ready immediately');
        assert.equal(await button.getAttribute('aria-label'), 'Confirm', 'same control now offers Confirm');
        await sleep(350);
        assert.equal(await button.getAttribute('data-confirm-ready'), 'false', 'fade does not admit an early action');
        await until(() => readConfirmTrace(button), trace => trace.readyAtMs !== null
          && trace.samples.at(-1).atMs - trace.readyAtMs >= 180, 'frames before and after availability');
        const trace = await readConfirmTrace(button, true);
        fs.writeFileSync(path.join(outputDir, 'next16-management-426-confirm-frames.json'), JSON.stringify(trace, null, 2));
        assert(trace.readyAtMs - trace.clickedAtMs >= CONFIRM_READY_FLOOR_MS,
          `admission follows the 1000 ms delay: ${JSON.stringify(trace)}`);
        const armed = trace.samples.filter(frame => frame.armed);
        assert(armed.length >= 10, 'record actual animation frames, not only a final still');
        assert(armed.some(frame => frame.confirmOpacity > 0.05 && frame.confirmOpacity < 0.95),
          'the Confirm glyph has an observed intermediate fade frame');
        assert(armed.some(frame => !frame.ready && frame.confirmOpacity >= 0.95),
          'Confirm finishes fading before it becomes available');
        assert(armed.some(frame => frame.ready), 'capture availability as well as the waiting state');
        for (let i = 0; i < armed.length; i += 1) {
          const frame = armed[i];
          assert(frame.wrapperOpacity >= 0.95, 'the label wrapper never blanks');
          if (i) assert(frame.confirmOpacity + 0.03 >= armed[i - 1].confirmOpacity,
            `Confirm never vanishes and reappears: ${JSON.stringify(armed.slice(Math.max(0, i - 1), i + 1))}`);
          if (frame.atMs - trace.armedAtMs >= 350) {
            assert(frame.confirmOpacity >= 0.95, 'Confirm stays visible across availability');
            assert(frame.originalOpacity <= 0.05, 'the original label stays faded out');
          }
          for (const key of ['x', 'y', 'width', 'height']) {
            assert(Math.abs(frame.rect[key] - box[key]) <= 2, `no animated ${key} shift`);
          }
        }
        observations.push({issue: 426, motion: 'no-preference', trace});
        const after = await button.boundingBox();
        for (const key of ['x', 'y', 'width', 'height']) {
          assert(Math.abs(after[key] - box[key]) <= 2,
            `armed control keeps its ${key} within 2 px (was ${box[key]}, now ${after[key]})`);
        }
        assert.equal(await page.locator('#production-management-confirm').count(), 0, 'no confirm dialog');
        assert.equal(await page.locator('#production-management-results').count(), 0, 'no results dialog');
        await shot('396-ready-faded');

        // Same-position proof: act with the original pointer coordinates.
        await page.mouse.click(cx, cy);
        await until(() => terminatePosts(), list => list.length === 1, 'exactly one terminate request');
        await until(() => agentStatus(id), status => status === 'terminated', 'agent terminated');
        assert.equal(terminatePosts().length, 1, 'no duplicate action request');
        assert.equal(writesMatching(recorder, /\/agents\/.*\/delete$/).length, 0, 'management never DELETEs agents');
        assert.equal(await page.locator('#production-management-results').count(), 0, 'no results dialog after acting');
        await shot('396-confirmed-once');

        await page.emulateMedia({reducedMotion: 'reduce'});
        await openCategory(page, 'Manage agents');
        const cancelRow = page.locator(`#settings-agent-management [data-management-agent="${cancel}"]`);
        const cancelControl = cancelRow.locator('button.ui-inline-confirm').first();
        await cancelControl.scrollIntoViewIfNeeded();
        const cancelBox = await cancelControl.boundingBox();
        assert(cancelBox, 'cancel control is visible');
        await startConfirmTrace(cancelControl);
        await page.mouse.click(cancelBox.x + cancelBox.width / 2, cancelBox.y + cancelBox.height / 2);
        await until(() => cancelControl.getAttribute('data-confirm-armed'), value => value === 'true',
          'reduced-motion control arms');
        await sleep(250);
        const reduced = await readConfirmTrace(cancelControl, true);
        fs.writeFileSync(path.join(outputDir, 'next16-management-426-reduced-frames.json'), JSON.stringify(reduced, null, 2));
        const reducedFrames = reduced.samples.filter(frame => frame.armed);
        assert(reducedFrames.length >= 2, 'capture reduced-motion frames');
        for (const frame of reducedFrames) {
          assert.equal(frame.transitionDuration, '0s', 'reduced motion removes the label transition');
          assert(frame.wrapperOpacity >= 0.95 && frame.confirmOpacity >= 0.95,
            'Confirm is visible throughout the reduced-motion waiting state');
        }
        assert.equal(await cancelControl.getAttribute('data-confirm-ready'), 'false',
          'reduced motion does not shorten admission');
        observations.push({issue: 426, motion: 'reduce', trace: reduced});
        await cancelControl.focus();
        await pressKey('Escape');
        await until(() => cancelControl.getAttribute('data-confirm-armed'), value => value === 'false',
          'Escape cancels arming');
        await sleep(CONFIRM_ARM_MS + 100);
        assert.equal(await cancelControl.getAttribute('data-confirm-ready'), 'false', 'cancelled timer cannot make ready');
        assert.equal(writesMatching(recorder, new RegExp(`/agents/${cancel}/(terminate|delete)$`)).length, 0,
          'cancelled arming performs no action');
        await shot('396-escape-cancelled');
        await cancelControl.click();
        await until(() => cancelControl.getAttribute('data-confirm-armed'), value => value === 'true', 're-arm before blur');
        await page.getByRole('button', {name: 'Refresh agents', exact: true}).focus();
        await until(() => cancelControl.getAttribute('data-confirm-armed'), value => value === 'false', 'blur cancels arming');
        await page.emulateMedia({reducedMotion: 'no-preference'});

        // Keyboard-only path: focused Enter arms, wait for ready, Enter acts once.
        const keyboardAgent = await newAgent('UI396 keyboard confirm');
        await openCategory(page, 'Manage agents');
        const keyRow = page.locator(`#settings-agent-management [data-management-agent="${keyboardAgent}"]`);
        const keyControl = keyRow.locator('button.ui-inline-confirm').first();
        await keyControl.focus();
        await pressKey('Enter');
        await until(() => keyControl.getAttribute('data-confirm-armed'), value => value === 'true',
          'focused Enter arms the control');
        assert.equal(writesMatching(recorder, new RegExp(`/agents/${keyboardAgent}/(terminate|delete)$`)).length, 0,
          'arming by keyboard performs no action');
        await until(() => keyControl.getAttribute('data-confirm-ready'), value => value === 'true',
          'keyboard-armed control becomes ready');
        await pressKey('Enter');
        await until(() => writesMatching(recorder, new RegExp(`/agents/${keyboardAgent}/(terminate|delete)$`)),
          list => list.length === 1, 'keyboard Enter performs exactly one action');
        await shot('396-keyboard-confirm');
      } finally {
        recorder.stop();
        await page.emulateMedia({reducedMotion: reducedMotion ? 'reduce' : 'no-preference'});
      }
      await terminate(id);
      await terminate(cancel);
      if (await settingsDialog(page).count()) await closeSettings(page).catch(() => {});
    });

    await runCase('management #425 termination notices auto-dismiss independently with the shared toast policy', async () => {
      const first = await newAgent('UI425 first notice');
      const second = await newAgent('UI425 second notice');
      const manual = await newAgent('UI425 manual dismiss');
      const failed = await newAgent('UI425 failed termination');
      const viewport = page.viewportSize();
      const reduced = await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches);
      const evidence = {times: {}, probes: []};
      const save = () => fs.writeFileSync(path.join(outputDir, 'next16-management-425-host-and-deadlines.json'), JSON.stringify(evidence, null, 2));
      const terminateInUi = async id => {
        const control = page.locator(`#settings-agent-management [data-management-agent="${id}"] button.ui-inline-confirm`).first();
        assert.equal(await control.getAttribute('aria-label'), 'Terminate', 'live row offers termination');
        await control.click();
        await until(() => control.getAttribute('data-confirm-ready'), value => value === 'true', 'termination confirmation ready');
        await control.click();
      };
      const notice = id => page.getByText(`${id}: Terminated; history retained, workspace removed`, {exact: true});
      // Text ranges expose every rendered line, including a wrapped UUID. A centre-only
      // locator check would miss the native-modal occlusion that originally passed #425.
      const frontmost = async (message, label, dialogId) => {
        await message.waitFor({state: 'visible', timeout: 4000});
        await until(() => message.evaluate(node => node.closest('dialog')?.id || null),
          id => id === dialogId, `${label}: the active host receives the notice`, 4000);
        const probe = await message.evaluate(node => {
          const toast = node.closest('[data-toast-id]');
          const range = document.createRange();
          range.selectNodeContents(node);
          const rect = box => ({x: box.x, y: box.y, width: box.width, height: box.height});
          const text = [...range.getClientRects()].filter(box => box.width > 0 && box.height > 0).map(box => {
            const inset = Math.min(1, box.width / 4, box.height / 4);
            const points = [[box.x + inset, box.y + inset], [box.right - inset, box.y + inset],
              [box.x + inset, box.bottom - inset], [box.right - inset, box.bottom - inset],
              [box.x + box.width / 2, box.y + box.height / 2]];
            return {...rect(box), hits: points.map(([x, y]) => {
              const hit = document.elementFromPoint(x, y);
              return {x, y, inside: !!hit && node.contains(hit), hit: hit && `${hit.tagName}.${hit.className}`};
            })};
          });
          return {at: Date.now(), id: toast.dataset.toastId, message: node.textContent,
            host: toast.closest('[data-toast-host]').dataset.toastHost,
            dialogId: toast.closest('dialog')?.id || null,
            viewport: {width: innerWidth, height: innerHeight}, rect: rect(toast.getBoundingClientRect()), text,
            visibleCopies: document.querySelectorAll(`[data-toast-id="${toast.dataset.toastId}"]`).length};
        });
        evidence.probes.push({label, ...probe});
        save();
        assert.equal(probe.dialogId, dialogId, `${label}: toast belongs to the frontmost modal, or body`);
        assert.equal(probe.visibleCopies, 1, `${label}: only one visible item owns this toast ID`);
        const contained = box => box.x >= 0 && box.y >= 0
          && box.x + box.width <= probe.viewport.width + 1 && box.y + box.height <= probe.viewport.height + 1;
        assert(contained(probe.rect), `${label}: whole notice is viewport-contained: ${JSON.stringify(probe)}`);
        assert(probe.text.length > 0 && probe.text.every(box => contained(box) && box.hits.every(hit => hit.inside)),
          `${label}: every message line is readable and hit-unobscured: ${JSON.stringify(probe)}`);
        await assertUnobstructed(message.locator('..').getByRole('button', {name: '×', exact: true}), `${label}: dismiss`);
        return probe.id;
      };
      const lifetime = (start, end, label) => {
        const elapsed = end - start;
        assert(elapsed >= 4500 && elapsed <= 6500,
          `${label}: shared 5000+300 deadline was neither premature nor restarted (${elapsed}ms)`);
      };
      const pattern = `**/api/v1/agents/${failed}/terminate`;
      const handler = route => route.fulfill({status: 500, contentType: 'application/json',
        body: JSON.stringify({error: 'injected_termination_failure'})});
      let failure;
      try {
        await page.emulateMedia({reducedMotion: 'no-preference'});
        await openManagement();
        await terminateInUi(first);
        await notice(first).waitFor({state: 'visible'});
        evidence.times.firstVisible = Date.now();
        const firstId = await frontmost(notice(first), 'success in Settings', 'settings-lane-dialog');
        assert.equal(await managementStatus(page).count(), 0, 'completed termination leaves no status overlay');

        await openCategory(page, 'Skills');
        await settingsDialog(page).locator('button.settings-inventory-item').filter({hasText: skillFixture.name}).first().click();
        await settingsDialog(page).getByRole('button', {name: 'Open shared skill editor', exact: true}).click();
        const nested = page.locator('#production-shared-editor-dialog');
        await nested.waitFor({state: 'visible'});
        assert.equal(await frontmost(notice(first), 'success in nested editor', 'production-shared-editor-dialog'), firstId);
        await shot('425-nested-host');
        await nested.getByRole('button', {name: /^Close /}).first().click();
        await nested.waitFor({state: 'detached'});
        assert.equal(await frontmost(notice(first), 'nested closes to Settings', 'settings-lane-dialog'), firstId);
        await settingsDialog(page).getByRole('button', {name: 'All items', exact: true}).click({timeout: 4000});
        const seedCard = settingsDialog(page).locator('button.settings-inventory-item').filter({hasText: skillFixture.name});
        await seedCard.first().waitFor({state: 'visible', timeout: 4000});
        assert.equal(await seedCard.count(), 1, 'nested host proof restores the seeded skill inventory before leaving Settings');
        await closeSettings();
        assert.equal(await frontmost(notice(first), 'Settings closes to body', null), firstId);
        await openManagement();
        assert.equal(await frontmost(notice(first), 'body returns to new Settings host', 'settings-lane-dialog'), firstId);
        await terminateInUi(second);
        await notice(second).waitFor({state: 'visible'});
        evidence.times.secondVisible = Date.now();
        await frontmost(notice(first), 'older overlapping success', 'settings-lane-dialog');
        await frontmost(notice(second), 'newer overlapping success', 'settings-lane-dialog');
        await shot('425-overlapping-notices');
        await notice(first).waitFor({state: 'detached', timeout: 7500});
        evidence.times.firstRemoved = Date.now();
        save();
        lifetime(evidence.times.firstVisible, evidence.times.firstRemoved, 'notice moved across hosts');
        await frontmost(notice(second), 'older expired, newer remains', 'settings-lane-dialog');
        await shot('425-older-expired-newer-retained');
        await notice(second).waitFor({state: 'detached', timeout: 7500});
        evidence.times.secondRemoved = Date.now();
        save();
        lifetime(evidence.times.secondVisible, evidence.times.secondRemoved, 'newer notice');

        await page.setViewportSize({width: 320, height: 740});
        await page.emulateMedia({reducedMotion: 'reduce'});
        await terminateInUi(manual);
        await notice(manual).waitFor({state: 'visible'});
        evidence.times.manualVisible = Date.now();
        const manualId = await frontmost(notice(manual), 'narrow reduced-motion success', 'settings-lane-dialog');
        await page.route(pattern, handler);
        await terminateInUi(failed);
        const errorNotice = page.getByText(new RegExp(`^${failed}: Terminate failed:.*injected_termination_failure`));
        await errorNotice.waitFor({state: 'visible'});
        evidence.times.errorVisible = Date.now();
        const errorId = await frontmost(errorNotice, 'narrow reduced-motion error', 'settings-lane-dialog');
        assert.notEqual(manualId, errorId, 'success and error have distinct shared notice IDs');
        await frontmost(notice(manual), 'older success remains beside error', 'settings-lane-dialog');
        assert.equal(await managementStatus(page).count(), 0, 'failed completion leaves no permanent result');
        await shot('425-narrow-success-and-error');
        await notice(manual).locator('..').getByRole('button', {name: '×', exact: true}).click({timeout: 4000});
        await notice(manual).waitFor({state: 'detached', timeout: 2000});
        evidence.times.manualRemoved = Date.now();
        save();
        assert(evidence.times.manualRemoved - evidence.times.manualVisible < 4500,
          'a real, non-forced × click dismissed its own notice before automatic expiry');
        assert(await settingsDialog(page).isVisible(), 'toast pointer events never close Settings as an outside click');
        assert.equal(await frontmost(errorNotice, 'manual success dismissal leaves newer error', 'settings-lane-dialog'), errorId);
        await shot('425-real-dismiss-settings-remains');
        await errorNotice.waitFor({state: 'detached', timeout: 7500});
        evidence.times.errorRemoved = Date.now();
        save();
        lifetime(evidence.times.errorVisible, evidence.times.errorRemoved, 'injected error notice');
        assert.notEqual(await agentStatus(failed), 'terminated', 'synthetic 500 never terminates the fixture');
        assert.equal(await managementStatus(page).count(), 0, 'no permanent status remains after expiry');
        observations.push({issue: 425, ...evidence});
        await shot('425-auto-dismissed');
      } catch (error) { failure = error; throw error; }
      finally {
        const problems = [];
        await page.unroute(pattern, handler).catch(error => problems.push(error.message));
        if (viewport) await page.setViewportSize(viewport).catch(error => problems.push(error.message));
        await page.emulateMedia({reducedMotion: reduced ? 'reduce' : 'no-preference'}).catch(error => problems.push(error.message));
        if (problems.length) {
          if (failure) failure.restoreProblems = problems;
          else throw new Error(`425 fixture restore: ${problems.join('; ')}`);
        }
      }
    });

    // ---------------------------------------------------------------- #407
    await runCase('management #407 mixed states retry only the eligible agents exactly once, partial failure continues', async () => {
      const send = input.sendToAgent || (async (id, text) => {
        const result = await apiStatus('POST', `agents/${id}/inbox`, {payload: text});
        assert(result.status < 300, `message send failed: ${result.status} ${result.body}`);
      });
      const ids = {};
      // The running fixture holds its provider turn for 25 s, so it starts only after the
      // healthy fixture has actually completed: an idle agent whose message is still queued
      // is indistinguishable from an idle agent between turns, and waiting for `idle` alone
      // can therefore accept the pre-dispatch value.
      const HEALTHY_REPLY = 'Runtime reply retained for: next16 management healthy';
      const normalizeReply = value => String(value || '').replace(/\s+/g, ' ').trim();
      const healthyCompleted = async () => {
        const rows = await api('GET', `agents/${ids.healthy}/history?limit=100&order=asc`);
        // History roles are serialised capitalised ("Assistant", "Tool"), so compare the
        // role case-insensitively rather than assuming one spelling.
        return Array.isArray(rows) && rows.some(row => row
          && String(row.role || '').toLowerCase() === 'assistant'
          && normalizeReply(textOf(row)) === HEALTHY_REPLY);
      };
      for (const [key, marker] of [['a', MARKERS.failedA], ['b', MARKERS.failedB],
        ['healthy', MARKERS.healthy], ['running', MARKERS.running]]) {
        ids[key] = await newAgent(`UI407 ${key}`);
        await send(ids[key], marker);
        if (key === 'healthy') {
          await until(healthyCompleted, completed => completed === true,
            'healthy fixture persisted its completed reply before the running fixture starts');
          await until(() => agentStatus(ids.healthy), status => status === 'idle',
            'healthy fixture is independently idle after that reply');
        }
      }
      await until(() => Promise.all([ids.a, ids.b].map(agentStatus)),
        ([a, b]) => a === 'errored' && b === 'errored', 'two agents failed through the real provider');
      await until(() => agentStatus(ids.healthy), status => status === 'idle', 'healthy agent stays idle');
      const runningStatus = await agentStatus(ids.running);
      assert.notEqual(runningStatus, 'errored', 'running agent is not errored');

      await openManagement();
      const retryButton = () => page.locator('#settings-agent-management')
        .getByRole('button', {name: 'Retry failed agents', exact: true});
      await retryButton().waitFor({state: 'visible'});
      // Mixed states are asserted at the moment of activation, not just earlier.
      assert.equal(await agentStatus(ids.healthy), 'idle', 'healthy agent is idle at activation');
      assert.equal(await agentStatus(ids.running), 'executing', 'running agent is executing at activation');
      assert.equal(await agentStatus(ids.a), 'errored', 'first failed agent is errored at activation');
      assert.equal(await agentStatus(ids.b), 'errored', 'second failed agent is errored at activation');
      // The product's retry action is global: every currently errored persistent agent
      // is eligible, so the expectation must stay global. Earlier cases in this module
      // can leave their own errored fixtures behind; those are the only agents cleaned
      // here. Foreign agents are never terminated, healthy or otherwise.
      const staleOwned = [...new Set(created)].filter(candidate => ![ids.a, ids.b].includes(candidate));
      for (const stale of staleOwned) {
        if (await agentStatus(stale) === 'errored') {
          await terminate(stale);
          await until(() => agentStatus(stale), status => status === 'terminated',
            `earlier owned failure ${stale} is cleaned up before the mixed-state case`);
        }
      }
      // The retry action is global, so the expectation is the full errored snapshot.
      // The two scripted ids must be inside it and the healthy/running ids outside;
      // a foreign errored agent is a real member of the snapshot (its owner failed to
      // clean up), never something this case may filter away.
      const eligible = (await api('GET', 'agents')).filter(agent =>
        agent && !agent.ephemeral_parent_id && (agent.status === 'errored'))
        .map(agent => agent.id).sort();
      for (const owned of [ids.a, ids.b]) {
        assert(eligible.includes(owned), `scripted failure ${owned} is eligible, saw ${JSON.stringify(eligible)}`);
      }
      assert(!eligible.includes(ids.healthy), 'healthy agent is not eligible before activation');
      assert(!eligible.includes(ids.running), 'running agent is not eligible before activation');
      const foreignEligible = eligible.filter(candidate => ![ids.a, ids.b].includes(candidate));
      if (foreignEligible.length) {
        observations.push(`#407 foreign eligible agents outside this case: ${foreignEligible.join(', ')}`);
      }

      const recorder = recordRequests();
      const retryPath = agentId => `/api/v1/agents/${agentId}/retry`;
      try {
        const failedPattern = `**/api/v1/agents/${ids.a}/retry`;
        // Hold the injected retry open so the disabled window is observable, then
        // fail it at the transport layer to prove partial-failure handling.
        let releaseHeld;
        let heldEntered = false;
        const held = new Promise(resolve => { releaseHeld = resolve; });
        const handler = async route => {
          // Flag before awaiting, so the check can wait on the held request
          // regardless of which id the sequential dispatcher picks first.
          if (route.request().url().endsWith(`/agents/${ids.a}/retry`)) heldEntered = true;
          await held;
          await route.fulfill({
            status: 500, contentType: 'application/json',
            body: JSON.stringify({error: 'injected_retry_failure'}),
          });
        };
        await page.route(failedPattern, handler);
        try {
          // The runtime dispatches the batch sequentially in id order, so either
          // agent may be in flight; nothing here assumes which one.
          await retryButton().click();
          await until(() => heldEntered, value => value === true,
            'the injected retry for the first eligible agent is in flight');
          assert.equal(writesTo(recorder, retryPath(ids.a)).length, 1,
            'the held retry is the observed in-flight request');

          const snapshot = () => ({
            a: writesTo(recorder, retryPath(ids.a)).length,
            b: writesTo(recorder, retryPath(ids.b)).length,
          });
          const whilePending = snapshot();
          // While a request is in flight the control must not accept a second
          // activation: real pointer click at the same coordinates, not a Locator
          // click (which would auto-wait until the control is enabled and act).
          const box = await retryButton().boundingBox();
          assert(box, 'retry control has a box while pending');
          await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
          await sleep(400);
          assert.deepEqual(snapshot(), whilePending, 'no extra retry request while a batch is pending');
          await shot('407-pending-activation-ignored');
        } finally {
          releaseHeld();
          await page.unroute(failedPattern, handler);
        }
        {
          await until(() => [...writesMatching(recorder, /\/agents\/[^/]+\/retry$/)].length,
            total => total === eligible.length,
            `every eligible agent retried exactly once (${eligible.length} in the snapshot)`);
          assert.equal(writesTo(recorder, retryPath(ids.a)).length, 1, 'first failed agent retried once');
          assert.equal(writesTo(recorder, retryPath(ids.b)).length, 1, 'second failed agent retried once');
          // Derive each id from an anchored match on the observed pathname. A positional
          // split returns the literal segment "agents" once the endpoint is
          // /api/v1/agents/<id>/retry, which reports a wrong id list while the requests
          // themselves are correct; the id must come from the path, not from an index.
          const retryIds = [...writesMatching(recorder, /\/agents\/[^/]+\/retry$/)]
            .map(entry => {
              const match = /^\/api\/v1\/agents\/([^/]+)\/retry$/.exec(entry.path);
              assert(match, `retry request uses the canonical endpoint, saw ${entry.path}`);
              return match[1];
            }).sort();
          for (const retried of retryIds) {
            assert(eligible.includes(retried),
              `retried ${retried} is a member of the global eligible snapshot`);
          }
          assert.deepEqual(retryIds, eligible, 'retry ids are exactly the eligible set, once each');
          assert.equal(writesTo(recorder, retryPath(ids.healthy)).length, 0, 'healthy agent is never retried');
          assert.equal(writesTo(recorder, retryPath(ids.running)).length, 0, 'running agent is never retried');
          await until(() => page.locator('#settings-agent-management').innerText(),
            text => text.includes(ids.a), 'per-id failure feedback names the exact failed agent id');
          assert.equal(await page.locator('#production-management-results').count(), 0, 'no results modal');
          await shot('407-partial-failure');
          await until(() => agentStatus(ids.b), status => status === 'idle', 'the non-injected retry recovers to idle');
        }
        const before = writesMatching(recorder, /\/agents\/[^/]+\/retry$/).length;
        await retryButton().click();
        await until(() => writesTo(recorder, retryPath(ids.a)).length, count => count === 2,
          'second activation retries only the still-eligible agent');
        await sleep(800);
        assert.equal(writesTo(recorder, retryPath(ids.b)).length, 1, 'recovered agent is not retried again');
        assert(writesMatching(recorder, /\/agents\/[^/]+\/retry$/).length > before,
          'retry still targets the remaining eligible agent');
        await shot('407-retry-second-activation');
      } finally { recorder.stop(); }
      for (const id of Object.values(ids)) await terminate(id);
      if (await settingsDialog(page).count()) await closeSettings(page).catch(() => {});
      // The andon this case runs leaves result rows behind; once Settings closes the
      // same region renders as a fixed overlay, so clear it before the next case runs.
      await clearManagementStatus(page, '#407 teardown');
    });

    // ---------------------------------------------------------------- #409
    await runCase('management #409 committed configuration syncs across two windows while a local draft stays local', async () => {
      const id = await newAgent('UI409 window sync');
      const other = await newAgent('UI409 integration owner');
      const second = await context.newPage();
      try {
        await second.goto(appUrl().href);
        await surface(second);
        await openAgent(page, id);
        await openLoadout(page, id);
        await openAgent(second, id);
        await openLoadout(second, id);
        // No inherited status region may sit in front of the editor's primary action.
        await clearManagementStatus(page, '#409 setup');
        await clearManagementStatus(second, '#409 setup, second window');

        // Committed name propagates without a reload.
        const nameA = field(page, '-name', id);
        await nameA.fill('UI409 renamed');
        await drawer(page).getByRole('button', {name: 'Save name', exact: true}).click();
        await until(() => field(second, '-name', id).inputValue(), value => value === 'UI409 renamed',
          'committed name appears in the second window without reload');
        await shot('409-name-cross-window');

        // Committed model + effort propagate through the canonical configuration write.
        // `{prefix}-configuration` exists only while model selection is `direct`
        // (surfaces/loadout/panel.rs:147); a fresh agent defaults to the canvas default.
        const modeSelect = field(page, '-model-mode', id);
        const modeValues = await modeSelect.locator('option').evaluateAll(nodes => nodes.map(node => node.value));
        assert(modeValues.includes('direct'),
          `model selection offers direct, saw ${JSON.stringify(modeValues)}`);
        await modeSelect.selectOption('direct');
        await until(() => field(page, '-model-configuration', id).count(), count => count === 1,
          'direct model selection reveals the model configuration field');
        const modelA = field(page, '-model-configuration', id);
        const options = await modelA.locator('option').evaluateAll(nodes => nodes.map(node => node.value));
        const current = await modelA.inputValue();
        const next = options.find(value => value && value !== current);
        assert(next, 'model configuration has an alternative value');
        await modelA.selectOption(next);
        const effortA = field(page, '-model-effort', id);
        const effortOptions = await effortA.locator('option').evaluateAll(nodes => nodes.map(node => node.value));
        const effortCurrent = await effortA.inputValue();
        const effortNext = effortOptions.find(value => value && value !== effortCurrent);
        assert(effortNext, 'reasoning effort has an alternative value to commit');
        await effortA.selectOption(effortNext);
        const applyControl = page.getByRole('button', {name: 'Apply name, model and effort', exact: true});
        // The editor grows once direct mode reveals model and effort, which can push the
        // apply control below the fold; an off-screen point makes elementFromPoint return
        // null and would fail the hit test for the wrong reason.
        await applyControl.scrollIntoViewIfNeeded({timeout: 4000});
        await assertUnobstructed(applyControl, 'the apply control');
        await applyControl.click();
        await until(() => field(second, '-model-mode', id).inputValue(), value => value === 'direct',
          'committed direct model selection reaches the second window');
        await until(() => field(second, '-model-configuration', id).inputValue(), value => value === next,
          'committed model reaches the second window');
        await until(() => field(second, '-model-effort', id).inputValue(), value => value === effortNext,
          'committed effort reaches the second window');
        await shot('409-model-cross-window');

        // Skill membership and skill edits propagate.
        const skill = `ui409-skill-${Date.now().toString(36)}`;
        ownedFixtures.skills.push(skill);
        const skillCreated = await apiStatus('POST', 'skills',
          {name: skill, description: 'UI409 membership', body: 'UI409 skill body'});
        assert(skillCreated.status < 300, `skill fixture created, saw ${skillCreated.status} ${skillCreated.body}`);
        const skillAttached = await apiStatus('POST', `agents/${id}/skills/${skill}`);
        assert(skillAttached.status < 300, `skill attach succeeded, saw ${skillAttached.status}`);
        await until(() => drawer(second).innerText(), text => text.includes(skill),
          'attached skill appears in the second window');
        const skillEdited = await apiStatus('PUT', `skills/${skill}`,
          {description: 'UI409 skill edit detail', body: 'UI409 skill body'});
        assert(skillEdited.status < 300, `skill edit succeeded, saw ${skillEdited.status}`);
        const detail = drawer(second).locator('.loadout-item-name p.ui-secondary')
          .filter({hasText: 'UI409 skill edit detail'});
        await until(() => detail.count(), count => count === 1,
          'skill edit detail refreshes in the second window Loadout item');
        await shot('409-skill-edit-cross-window');
        const skillDetached = await apiStatus('DELETE', `agents/${id}/skills/${skill}`);
        assert(skillDetached.status < 300, `skill detach succeeded, saw ${skillDetached.status}`);
        await until(() => drawer(second).innerText(), text => !text.includes(skill),
          'detached skill disappears in the second window');

        // Integration membership propagates; the disposable definition is created
        // on a different agent and only attached to the window's agent.
        const integration = await api('POST', `agents/${other}/integrations`, {
          kind: 'http', name: 'UI409 integration', url: 'https://example.com/next16-ui409',
          method: 'GET', headers: {}, body_schema: {type: 'object'}, auth_kind: 'none',
          tool_name: `ui409_tool_${Date.now().toString(36)}`, tool_description: 'UI409 membership only',
        });
        const integrationId = integration && (integration.id || integration.integration_id || integration.int_id);
        if (integrationId) ownedFixtures.integrations.push({owner: other, id: integrationId});
        assert(integrationId, `integration creation returned an id, saw ${JSON.stringify(integration)}`);
        const attached = await apiStatus('POST', `agents/${id}/integrations/${integrationId}/attach`);
        assert(attached.status < 300, `integration attach succeeded, saw ${attached.status}`);
        await until(() => drawer(second).innerText(), text => text.includes('UI409 integration'),
          'attached integration appears in the second window');
        const detached = await apiStatus('DELETE', `agents/${id}/integrations/${integrationId}/attachment`);
        assert(detached.status < 300, `integration detach succeeded, saw ${detached.status}`);
        await until(() => drawer(second).innerText(), text => !text.includes('UI409 integration'),
          'detached integration disappears in the second window');
        await shot('409-integration-cross-window');

        // Clean commit propagates live: no draft in B, A commits the body and B's
        // field must follow without any goto/reload.
        const editorA = instructionsEditor(page, id);
        const cleanBody = 'UI409 clean committed from A';
        await field(page, '-instructions', id).click();
        await field(page, '-instructions', id).press('Control+a');
        await page.keyboard.type(cleanBody);
        await editorA.getByRole('button', {name: 'Apply', exact: true}).click();
        await until(() => api('GET', `agents/${id}`), row => row.system_prompt === cleanBody,
          'clean body commit persisted');
        await until(() => field(second, '-instructions', id).inputValue(), value => value === cleanBody,
          'clean committed body syncs live into the second window without reload');
        await shot('409-clean-prompt-live-sync');

        // A local draft in the second window is neither saved nor overwritten by a remote commit.
        const draftB = field(second, '-instructions', id);
        await draftB.click();
        await draftB.press('Control+a');
        await second.keyboard.type('UI409 local draft only');
        await field(page, '-instructions', id).click();
        await field(page, '-instructions', id).press('Control+a');
        await page.keyboard.type('UI409 committed from A');
        await editorA.getByRole('button', {name: 'Apply', exact: true}).click();
        await until(() => api('GET', `agents/${id}`), saved => saved.system_prompt === 'UI409 committed from A',
          'commit from window A persisted');
        assert.equal(await draftB.inputValue(), 'UI409 local draft only',
          'remote commit does not overwrite the local draft');
        assert.equal(await api('GET', `agents/${id}`).then(saved => saved.system_prompt), 'UI409 committed from A');
        await shot('409-draft-preserved');

        // Reload consistency: the persisted value, not the abandoned draft, is shown.
        await second.reload();
        await surface(second);
        await openAgent(second, id);
        await openLoadout(second, id);
        assert.equal(await field(second, '-instructions', id).inputValue(), 'UI409 committed from A',
          'reload shows the committed body');
        assert.equal(await field(second, '-name', id).inputValue(), 'UI409 renamed');
        await shot('409-reload-consistent');
      } finally {
        await second.close().catch(() => {});
      }
      await terminate(id);
      await terminate(other);
    });

    // ---------------------------------------------------------------- #314
    await runCase('management #314 human full-body skill edit saves, reads back and reaches real use', async () => {
      const owner = skillFixture.owner || 'ui-next16-scout';
      const host = skillFixture.host || 'ui-fixture-active';
      const skills = await api('GET', 'skills');
      const fixture = (Array.isArray(skills) ? skills : (skills && skills.skills) || [])
        .find(entry => entry.name === skillFixture.name);
      assert(fixture, `canonical seeded Scout fixture "${skillFixture.name}" must exist; no human-created fallback is accepted`);
      const before = await api('GET', `skills/${skillFixture.name}`);
      assert.equal(before.created_by_agent_id, owner,
        `fixture is owned by the seeded Scout identity, saw ${before.created_by_agent_id}`);
      const ownerAgent = await api('GET', `agents/${owner}`);
      assert.equal(ownerAgent.is_skill_scout, true, 'fixture owner carries is_skill_scout');
      assert.equal(ownerAgent.ephemeral_parent_id, host,
        `fixture owner is an ephemeral child of ${host}, saw ${ownerAgent.ephemeral_parent_id}`);
      assert.notEqual(ownerAgent.status, 'terminated', 'fixture owner is still live');
      const hostSkills = await api('GET', `agents/${host}/skills`);
      const hostList = Array.isArray(hostSkills) ? hostSkills : (hostSkills && hostSkills.skills) || null;
      if (!Array.isArray(hostList)) {
        throw Object.assign(new Error('HARNESS_UNAVAILABLE: #314 cannot read the host skill association'), {code: 'HARNESS_UNAVAILABLE'});
      }
      const association = hostList.find(item => item && item.name === skillFixture.name);
      assert(association, `fixture is associated with the seeded host ${host}`);
      assert.equal(association.attached_by, 'scout',
        `fixture association on ${host} stays scout-attached, saw ${association.attached_by}`);

      await openSettings(page);
      await openCategory(page, 'Skills');
      // `has` is evaluated relative to the outer button, so an inner locator anchored
      // at #settings-lane-dialog (an ancestor) can never match a descendant. Use a
      // relative text match on the card instead.
      const inventoryItem = settingsDialog(page).locator('button.settings-inventory-item')
        .filter({hasText: skillFixture.name}).first();
      await inventoryItem.waitFor({state: 'visible'});
      await inventoryItem.click();
      await settingsDialog(page).getByRole('button', {name: 'Open shared skill editor', exact: true}).click();
      const dialog = page.locator('#production-shared-editor-dialog');
      await dialog.waitFor({state: 'visible'});
      const byLabel = dialog.getByLabel('Main instructions').first();
      const body = (await byLabel.count()) ? byLabel : dialog.locator('#production-shared-editor-Body').first();
      await body.click();
      await body.press('Control+a');
      await page.keyboard.type(REWRITTEN_BODY);
      await dialog.getByRole('button', {name: 'Apply', exact: true}).click();
      await until(() => api('GET', `skills/${skillFixture.name}`), saved => saved.body.includes('UI314-REWRITTEN-BODY'),
        'rewritten body persisted');
      const after = await api('GET', `skills/${skillFixture.name}`);
      assert.equal(after.created_by_agent_id, owner, 'readback keeps the seeded Scout owner');
      await shot('314-skill-editor-saved');

      const target = await newAgent('UI314 use rewritten skill');
      const use = await api('POST', `agents/${target}/use_skill`,
        {name: skillFixture.name, inputs: {}, mode: 'isolated'});
      assert(use && use.fork_id, 'use_skill returned a fork');
      const forkId = use.fork_id;
      created.push(forkId);
      await until(() => api('GET', `agents/${forkId}/history?limit=100&order=asc`),
        rows => Array.isArray(rows) && rows.some(row => textOf(row).includes('UI314-REWRITTEN-BODY')),
        'the actual fork history carries the rewritten body');
      if (!providerRequests) {
        throw Object.assign(new Error('HARNESS_UNAVAILABLE: #314 requires a readable provider '
          + 'request log (providerRequestLog path or providerRequests()); fork-history evidence '
          + 'alone is supplementary and cannot complete the final check'), {code: 'HARNESS_UNAVAILABLE'});
      }
      const logText = await until(providerRequests,
        text => text.includes('UI314-REWRITTEN-BODY') || text.includes('UI lifecycle next16 rewritten skill'),
        'scripted provider received the rewritten body (fresh request receipt)');
      // Publish a focused receipt so the artifact carries the evidence the label
      // points at, instead of requiring a reader to scan the whole runner log.
      try {
        const matched = String(logText).split('\n')
          .filter(line => line.includes('UI314-REWRITTEN-BODY') || line.includes('UI lifecycle next16 rewritten skill'));
        fs.writeFileSync(path.join(outputDir, 'next16-management-314-provider-requests.jsonl'),
          matched.slice(-5).join('\n') + '\n');
        fs.writeFileSync(path.join(outputDir, 'next16-management-314-evidence.json'), JSON.stringify({
          marker: 'UI314-REWRITTEN-BODY',
          skill: skillFixture.name,
          fork_id: forkId,
          provider_request_lines: matched.length,
          log_bytes: String(logText).length,
        }, null, 2) + '\n');
      } catch (error) {
        ownedFixtures.problems.push(`#314 receipt write failed: ${error.message}`);
      }
      await terminate(target);
      // The shared editor is a modal <dialog>; leaving it open intercepts the
      // Settings close affordance and would abort every later case.
      const closeEditor = dialog.getByRole('button', {name: /^Close /}).first();
      await closeEditor.click({timeout: 10000});
      await dialog.waitFor({state: 'detached'});
      assert.equal(await dialog.count(), 0, 'shared editor dialog is closed before Settings teardown');
      if (await settingsDialog(page).count()) await closeSettings(page).catch(() => {});
    });

    // ------------------------------------------------------ supplemental API
    await check('management supplemental #303 revival numbering keeps ids and histories separate', async () => {
      const original = await newAgent('UI303 carl');
      await api('POST', `agents/${original}/terminate`, {});
      const replacement = await newAgent('UI303 carl');
      const revived = await api('POST', `agents/${original}/restore`, {});
      assert.equal(revived && revived.restored, true, 'restore reports restored:true');
      const restored = await api('GET', `agents/${original}`);
      assert(/\(1\)$/.test(restored.title), `revived identity gets a numbered title, saw ${restored.title}`);
      assert.equal((await api('GET', `agents/${replacement}`)).title, 'UI303 carl');
      assert.notEqual(original, replacement);
      await terminate(original);
      await terminate(replacement);
    });

    await check('management supplemental #335 display names admit case-insensitively without merging', async () => {
      const id = await newAgent('UI335 Alice');
      const collision = await apiStatus('POST', 'agents', {title: 'ui335 alice'});
      assert.equal(collision.status, 409, `case-insensitive collision must be 409, saw ${collision.status}`);
      assert.equal((await api('GET', `agents/${id}`)).title, 'UI335 Alice', 'spelling preserved');
      await terminate(id);
    });

    result = {created: [...created], checks: true, shots, observations};
  } catch (error) {
    primaryError = error;
    if (error && typeof error === 'object') error.created = [...created];
  } finally {
    // Restore navigation/overlay state so a failed check cannot cascade into the
    // next one, terminate everything this module created, and remove only its
    // own fixtures. Seeded scout resources and foreign agents are never touched.
    await restoreUi(ownedFixtures.problems);
    for (const id of [...created]) await terminate(id);
    for (const skill of ownedFixtures.skills) {
      const result = await apiStatus('DELETE', `skills/${skill}`).catch(error => ({status: 0, error: String(error)}));
      if (!((result.status >= 200 && result.status < 300) || result.status === 404)) {
        ownedFixtures.problems.push(`skill ${skill}: ${result.status || result.error}`);
      }
    }
    for (const fixture of ownedFixtures.integrations) {
      // Canonical deletion is scoped to the owning agent, not /integrations/{id}.
      const result = await apiStatus('DELETE', `agents/${fixture.owner}/integrations/${fixture.id}`)
        .catch(error => ({status: 0, error: String(error)}));
      if (!((result.status >= 200 && result.status < 300) || result.status === 404)) {
        ownedFixtures.problems.push(`integration ${fixture.id}: ${result.status || result.error}`);
      }
    }
    if (!primaryError && ownedFixtures.problems.length) {
      const teardownError = new Error(`management teardown problems: ${ownedFixtures.problems.join('; ')}`);
      teardownError.created = [...created];
      throw teardownError;
    }
  }
  if (primaryError) throw primaryError;
  return result;
}

async function cleanupNext16Management({context} = {}, created = []) {
  const ids = [...new Set((created || []).filter(Boolean))];
  if (!ids.length) return 0;
  const base = new URL(context.pages()[0] ? context.pages()[0].url() : 'http://127.0.0.1');
  let cleaned = 0;
  for (const id of ids) {
    try {
      const response = await context.request.fetch(new URL(`/api/v1/agents/${id}/terminate`, base).href, {
        method: 'POST', headers: {Origin: base.origin},
      });
      if (response.ok() || response.status() === 409) cleaned += 1;
    } catch { /* cleanup is best effort; the caller re-checks STATUS=terminated */ }
  }
  return cleaned;
}

module.exports = {
  runNext16Management,
  cleanupNext16Management,
  SELECTORS: {
    productionSurface: '[data-production-ui="opt-in"]',
    agentRow: '.ui-shell-agent-row[data-agent-id]',
    loadoutDrawer: 'aside.ui-shell-loadout',
    loadoutName: '[id^="production-loadout"][id$="-name"]',
    loadoutInstructions: '[id^="production-loadout"][id$="-instructions"]',
    loadoutModelConfiguration: '[id^="production-loadout"][id$="-model-configuration"]',
    loadoutModelEffort: '[id^="production-loadout"][id$="-model-effort"]',
    settingsDialog: '#settings-lane-dialog',
    settingsCategory: '#settings-category',
    managementSection: '#settings-agent-management',
    managementRow: '[data-management-agent]',
    inlineConfirm: 'button.ui-inline-confirm',
    inlineConfirmLabel: '.ui-inline-confirm-label',
    sharedSkillEditor: '#production-shared-editor-dialog',
    sharedSkillBody: '#production-shared-editor-Body',
    forbiddenDialogs: ['#production-management-confirm', '#production-management-results'],
  },
  MANAGEMENT_MARKERS: MARKERS,
  CONFIRM_ARM_MS,
  CONFIRM_READY_FLOOR_MS,
  confirmArmedAt,
  // Backwards-compatible names used by earlier wiring notes.
  runManagement: runNext16Management,
  cleanupManagement: cleanupNext16Management,
};
