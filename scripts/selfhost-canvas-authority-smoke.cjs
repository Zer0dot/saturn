#!/usr/bin/env node
// Local managed-VM authority acceptance. Run against a disposable, fresh guest
// only. The launcher URL stays in a private file; never print Playwright errors,
// which can echo URLs, fragments, cookies or request bodies.
const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { lstat, readFile, writeFile } = require('node:fs/promises');
const { parseArgs } = require('node:util');
const { chromium } = require('playwright-core');

const WAIT = 45000;
const api = '/api/v1';
const delegate = `${api}/operator/canvas-session`;
const launch = `${api}/operator/session`;
const childPath = /^\/c\/[a-zA-Z0-9_-]{1,64}$/;
const checks = {};
let phase = 'setup';

function step(name) {
  phase = name;
  return () => { checks[name] = true; };
}

const at = (page, path, status) => page.waitForResponse(response =>
  new URL(response.url()).pathname === path && (status === undefined || response.status() === status),
);

const call = (page, uri, method = 'GET', body) => page.evaluate(async ({ uri, method, body }) => {
  const response = await fetch(uri, {
    method,
    ...(body === undefined ? {} : {
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    }),
  });
  return { status: response.status, body: await response.json().catch(() => null) };
}, { uri, method, body });

function expect(result, status, code) {
  assert.equal(result.status, status);
  if (code) assert.equal(result.body?.code, code);
  return result.body;
}

function safeLanding(page, prefix) {
  const url = new URL(page.url());
  assert.equal(url.pathname, `${prefix}/`);
  assert.ok(url.hash === '' || url.hash === '#saturn/new');
  assert.deepEqual([...url.searchParams], [['ui-production', '1']]);
}

async function childCreate(page, prefix, name) {
  await page.locator('.ui-shell-canvas-switch').click();
  await page.getByRole('button', { name: 'New canvas', exact: true }).click();
  const created = page.waitForResponse(response =>
    new URL(response.url()).pathname === `${prefix}${api}/canvases` && response.request().method() === 'POST',
  );
  const input = page.getByRole('textbox', { name: 'Canvas name', exact: true });
  await input.fill(name);
  await input.press('Enter');
  const receipt = await created;
  assert.equal(receipt.status(), 201);
  const target = (await receipt.json()).path;
  assert.match(target, childPath);
  await page.waitForURL(url => url.pathname === `${target}/`);
  safeLanding(page, target);
  return target;
}

async function browserCheck(base, initial) {
  const browser = await chromium.launch({ headless: true });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    await context.route(url => url.origin !== base.origin, route => route.abort());
    const open = async () => {
      const page = await context.newPage();
      page.setDefaultTimeout(WAIT);
      return page;
    };
    let page = await open();
    let passed = step('launcher_default');
    const bootstrap = at(page, launch, 204);
    const loggedOut = at(page, `${api}/me`, 401);
    const wasm = page.waitForResponse(response => response.ok() && new URL(response.url()).pathname.endsWith('.wasm'));
    await page.goto(initial.href);
    await bootstrap;
    await loggedOut;
    safeLanding(page, '');
    const artifact = createHash('sha256').update(await (await wasm).body()).digest('hex');
    const launcher = (await context.cookies(`${base.origin}${api}/me`)).find(c => c.name === 'saturn_operator');
    assert.equal(launcher?.path, api);
    assert.equal(launcher?.httpOnly, true);
    passed();

    passed = step('default_protected');
    const user = expect(await call(page, `${api}/login`, 'POST', { display_name: 'Canvas proof owner' }), 200);
    assert.ok(user.id);
    const defaultMe = at(page, `${api}/me`, 200);
    await page.reload();
    assert.equal((await (await defaultMe).json()).id, user.id);
    const seed = 'authority-proof-source';
    const fork = 'authority-proof-fork';
    expect(await call(page, `${api}/skills`, 'POST', { name: seed, description: 'Disposable fixture', body: 'Synthetic note.\n' }), 201);
    passed();

    passed = step('create_and_switch');
    const delegated = at(page, delegate, 204);
    const firstChild = page.waitForResponse(response => {
      const path = new URL(response.url()).pathname;
      return response.status() === 200 && path.endsWith(`${api}/me`) && childPath.test(path.slice(0, -(api.length + 3)));
    });
    const a = await childCreate(page, '', 'Authority fixture A');
    const me = await firstChild;
    assert.equal(new URL(me.url()).pathname, `${a}${api}/me`);
    assert.equal((await me.json()).id, user.id);
    passed();

    passed = step('child_scoped_grant');
    assert.deepEqual((await delegated).request().postDataJSON(), { canvas_id: a.slice(3) });
    const childCookies = await context.cookies(`${base.origin}${a}${api}/me`);
    const scoped = childCookies.find(c => c.name === 'saturn_canvas_operator');
    assert.equal(scoped?.path, `${a}${api}`);
    assert.equal(scoped?.httpOnly, true);
    assert.equal(scoped?.sameSite, 'Lax');
    assert.ok(childCookies.some(c => c.name === 'saturn_user'));
    assert.ok(!childCookies.some(c => c.name === 'saturn_operator'));
    assert.ok(!(await context.cookies(`${base.origin}${api}/me`)).some(c => c.name === 'saturn_canvas_operator'));
    passed();

    passed = step('child_protected');
    expect(await call(page, `${a}${api}/canvas/access`), 204);
    assert.equal(expect(await call(page, `${a}${api}/skills/${seed}/fork`, 'POST', { name: fork }), 201).name, fork);
    assert.equal(expect(await call(page, `${a}${api}/skills/${fork}`), 200).body, 'Synthetic note.\n');
    passed();

    passed = step('github_unconfigured_domain_gate');
    assert.equal(expect(await call(page, `${a}${api}/auth/github/status`), 200).connected, false);
    expect(await call(page, `${a}${api}/auth/github/repositories`), 503, 'github_not_configured');
    expect(await call(page, `${a}${api}/auth/github/pool`, 'PUT', { repo_ids: [] }), 503, 'github_not_configured');
    passed();

    passed = step('reload_new_tab_direct');
    const reload = at(page, `${a}${api}/me`, 200);
    await page.reload();
    assert.equal((await (await reload).json()).id, user.id);
    const secondTab = await open();
    const childHome = `${base.origin}${a}/?ui-production=1`;
    const tabMe = at(secondTab, `${a}${api}/me`, 200);
    await secondTab.goto(childHome);
    assert.equal((await (await tabMe).json()).id, user.id);
    await context.clearCookies({ name: 'saturn_canvas_operator' });
    const directExchange = at(secondTab, delegate, 204);
    const directMe = at(secondTab, `${a}${api}/me`, 200);
    await secondTab.goto(childHome);
    await directExchange;
    assert.equal((await (await directMe).json()).id, user.id);
    safeLanding(secondTab, a);
    await secondTab.close();
    passed();

    passed = step('second_canvas_isolation');
    const otherGrant = at(page, delegate, 204);
    const b = await childCreate(page, a, 'Authority fixture B');
    assert.notEqual(a, b);
    assert.deepEqual((await otherGrant).request().postDataJSON(), { canvas_id: b.slice(3) });
    const bUrl = `${base.origin}${b}${api}/me`;
    const bCookies = await context.cookies(bUrl);
    assert.equal(bCookies.filter(c => c.name === 'saturn_canvas_operator').length, 1);
    assert.equal(bCookies.find(c => c.name === 'saturn_canvas_operator').path, `${b}${api}`);
    assert.equal(expect(await call(page, `${b}${api}/me`), 200).id, user.id);
    assert.equal(expect(await call(page, `${a}${api}/me`), 200).id, user.id);
    passed();

    passed = step('invite_member_only');
    const invitation = expect(await call(page, `${a}${api}/canvas/invites`, 'POST'), 201);
    assert.match(invitation.token, /^[a-zA-Z0-9_-]{1,1024}$/);
    const outsider = expect(await call(page, `${api}/login`, 'POST', { display_name: 'Canvas proof member' }), 200);
    assert.notEqual(outsider.id, user.id);
    expect(await call(page, `${a}${api}/me`), 403, 'not_canvas_member');
    expect(await call(page, `${b}${api}/me`), 403, 'not_canvas_member');
    await page.close();
    page = await open();
    const invited = at(page, delegate, 204);
    const invitedMe = at(page, `${a}${api}/me`, 200);
    await page.goto(`${childHome}#/invite/${invitation.token}`);
    await invited;
    assert.equal((await (await invitedMe).json()).id, outsider.id);
    safeLanding(page, a);
    const members = expect(await call(page, `${a}${api}/canvas/members`), 200);
    assert.equal(members.find(member => member.user_id === outsider.id)?.role, 'member');
    expect(await call(page, `${a}${api}/canvas/members/${user.id}`, 'DELETE'), 403, 'not_canvas_owner');
    expect(await call(page, `${b}${api}/me`), 403, 'not_canvas_member');
    passed();

    passed = step('default_retained');
    assert.equal(expect(await call(page, `${api}/me`), 200).id, outsider.id);
    assert.equal(expect(await call(page, `${api}/skills/${seed}`), 200).body, 'Synthetic note.\n');
    assert.ok((await context.cookies(`${base.origin}${api}/me`)).some(c => c.name === 'saturn_operator' && c.path === api));
    passed();
    return { schema: 1, passed: true, chromium: browser.version(), served_wasm_sha256: artifact, checks };
  } finally {
    await browser.close();
  }
}

async function main() {
  const { values: args } = parseArgs({ options: {
    'base-url': { type: 'string' },
    'initial-url-file': { type: 'string' },
    receipt: { type: 'string' },
  } });
  assert.ok(args['base-url'] && args['initial-url-file'] && args.receipt);
  const base = new URL(args['base-url']);
  assert.ok(base.hostname === 'localhost' || base.hostname === '127.0.0.1');
  assert.equal(base.protocol, 'http:');
  assert.ok(base.port);
  assert.equal(base.href, `${base.origin}/`);
  const metadata = await lstat(args['initial-url-file']);
  assert.ok(metadata.isFile() && !(metadata.mode & 0o077) && metadata.size <= 4096);
  const raw = (await readFile(args['initial-url-file'], 'utf8')).trim();
  const initial = new URL(raw);
  assert.equal(initial.origin, base.origin);
  assert.equal(initial.pathname, '/');
  assert.equal(initial.search, '');
  assert.equal(initial.username + initial.password, '');
  assert.match(initial.hash, /^#operator=[0-9A-Za-z_-]{32,256}$/);
  initial.searchParams.set('ui-production', '1');
  const result = await browserCheck(base, initial);
  phase = 'receipt';
  await writeFile(args.receipt, `${JSON.stringify(result, null, 2)}\n`, { flag: 'wx', mode: 0o600 });
  console.log('Canvas authority browser checks passed.');
}

function reportFailure() {
  console.error(`Canvas authority browser check failed: ${phase}`);
  process.exitCode = 1;
}

// Waiters may reject while an earlier operation is still in progress. Do not
// let Node's default diagnostics include a credential-bearing browser URL.
process.on('unhandledRejection', reportFailure);
main().catch(reportFailure);
