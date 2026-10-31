// Structural dispatch and fail-closed accounting, independent of Playwright.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const {execFileSync} = require('node:child_process');
const COUNTS = {full:164, management:41};
function loadManifest(file, root, head) {
  assert(file, 'launcher run manifest is required');
  const manifest = JSON.parse(fs.readFileSync(file, 'utf8'));
  assert.equal(manifest.schema, 1);
  assert.equal(manifest.source_head, head, 'manifest source head');
  assert.match(manifest.nonce, /^[a-f0-9]{32}$/);
  assert(Object.hasOwn(COUNTS, manifest.profile), 'unknown browser profile');
  assert.equal(manifest.full_count, 164);
  assert(Array.isArray(manifest.expected_names) && manifest.expected_names.every(name => typeof name === 'string'));
  assert.equal(manifest.expected_names.length, COUNTS[manifest.profile]);
  assert.equal(new Set(manifest.expected_names).size, manifest.expected_names.length);
  assert(Array.isArray(manifest.not_selected));
  assert.equal(new Set([...manifest.expected_names,...manifest.not_selected]).size, 164);
  assert.equal(manifest.expected_names.length + manifest.not_selected.length, 164);
  assert(manifest.source_files && Object.keys(manifest.source_files).length, 'source hashes required');
  for (const [name, hash] of Object.entries(manifest.source_files)) {
    const source = path.resolve(root, name);
    assert(source.startsWith(path.resolve(root) + path.sep), 'source path must remain in checkout');
    assert.equal(crypto.createHash('sha256').update(fs.readFileSync(source)).digest('hex'), hash, 'manifest source bytes');
  }
  const canonical = JSON.parse(execFileSync('python3', ['-I', '-B', '-c', `
import importlib.util,json,sys
from pathlib import Path
root=Path(sys.argv[1]).resolve(strict=True)
spec=importlib.util.spec_from_file_location('ui_runtime_profile',root/'scripts/ui-runtime-profile.py')
policy=importlib.util.module_from_spec(spec);spec.loader.exec_module(policy)
print(json.dumps(policy.make_manifest(root,sys.argv[2],sys.argv[3],sys.argv[4])))
`, path.resolve(root), manifest.profile, head, manifest.nonce],
  {cwd:path.resolve(root), shell:false, encoding:'utf8', timeout:5000, killSignal:'SIGKILL', maxBuffer:1024*1024}));
  assert.deepEqual(manifest, canonical, 'manifest does not match current source registry');
  return manifest;
}
function identity(manifest) {
  return {schema:1, source_head:manifest.source_head, nonce:manifest.nonce, profile:manifest.profile};
}
async function runSection(profile, section, action) {
  assert(Object.hasOwn(COUNTS, profile), 'unknown browser profile');
  assert(['full','management','configuration'].includes(section), 'unknown structural section');
  if (profile === 'full' || section !== 'full') return action();
}
function validateResults(manifest, result) {
  for (const [key, value] of Object.entries(identity(manifest))) assert.equal(result[key], value, 'stale result ' + key);
  assert.equal(result.complete, true, 'incomplete browser lifecycle');
  assert(Array.isArray(result.checks), 'actual checks required');
  for (const row of result.checks) {
    assert(row && typeof row.name === 'string' && typeof row.passed === 'boolean', 'malformed actual outcome');
    assert.equal(row.passed, true, 'failed child: ' + row.name);
    assert(!row.error, 'check retained an error: ' + row.name);
  }
  const names = result.checks.map(row => row.name);
  assert.equal(new Set(names).size, names.length, 'duplicate actual checks');
  assert.deepEqual(names.slice().sort(), manifest.expected_names.slice().sort(), 'missing or unexpected actual checks');
  assert.deepEqual(result.failures, [], 'lifecycle or cleanup faults');
  assert.deepEqual(result.errors, [], 'uncaught browser errors');
}
function safeLocation(value) {
  if (typeof value !== 'string' || value.length > 8192) return {kind:'unknown'};
  try {
    const url = new URL(value);
    if (url.protocol === 'http:' || url.protocol === 'https:')
      return {kind:'http', origin:url.origin.slice(0, 192), path:url.pathname.slice(0, 256)};
    return {kind:'opaque', scheme:url.protocol.slice(0, 32)};
  } catch { return {kind:'unknown'}; }
}
function stackLocations(value) {
  if (typeof value !== 'string') return {frames:[], truncated:false};
  const prefix = value.slice(0, 8192), lines = prefix.split('\n');
  if (value.length > prefix.length && !prefix.endsWith('\n')) lines.pop();
  lines.shift();
  const frames = [];
  for (const line of lines) {
    const match = line.match(/((?:https?|blob|data|file|about):\S+?|<anonymous>):(\d+):(\d+)\)?$/);
    if (match) frames.push({location:match[1] === '<anonymous>' ? {kind:'anonymous'} : safeLocation(match[1]),
      line:Number(match[2]), column:Number(match[3])});
  }
  return {frames:frames.slice(0, 8), truncated:value.length > 8192 || frames.length > 8};
}
function observeBrowserErrors(browser, errors, readProgress = () => ({active:[]})) {
  const diagnostics = {clock:'Node observation; not browser throw time', total:0, dropped:0, metadataFaults:0, records:[]};
  let contexts = 0, pages = 0;
  const create = browser.newContext.bind(browser);
  browser.newContext = async (...args) => {
    const context = await create(...args), contextId = ++contexts;
    context.on('page', page => {
      const pageId = ++pages;
      page.on('pageerror', error => {
        let message;
        try { message = error.message; } catch { message = '[pageerror message unavailable]'; }
        errors.push(typeof message === 'string' ? message : '[pageerror message unavailable]');
        diagnostics.total++;
        if (diagnostics.records.length >= 128) { diagnostics.dropped++; return; }
        try {
          const progress = readProgress();
          const record = {messageIndex:errors.length - 1, contextId, pageId,
            observedAt:Date.now(), observedMonotonicMs:Number(process.hrtime.bigint()) / 1e6,
            observedDuring:(progress.active || []).slice(-8).map(name => String(name).slice(0, 120)),
            observedTopLevelPage:safeLocation(page.url()), reportedStack:stackLocations(error.stack)};
          while (Buffer.byteLength(JSON.stringify(record)) > 2048 && record.reportedStack.frames.length) {
            record.reportedStack.frames.pop(); record.reportedStack.truncated = true;
          }
          assert(Buffer.byteLength(JSON.stringify(record)) <= 2048, 'bounded error metadata');
          diagnostics.records.push(record);
        } catch { diagnostics.metadataFaults++; diagnostics.dropped++; }
      });
    });
    return context;
  };
  return diagnostics;
}
module.exports = {loadManifest, identity, runSection, validateResults, observeBrowserErrors, safeLocation, stackLocations};
