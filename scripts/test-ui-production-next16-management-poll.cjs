'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const filename = path.join(__dirname, 'ui-production-next16-management-runtime.cjs');
const source = fs.readFileSync(filename, 'utf8');
const poll = source.match(/const saved = await until\(\(\) => api\('GET', `agents\/\$\{id\}`\),\s*(row => [^\n]+), 'guidance commit readable from the API'\);/);
assert(poll, 'instruction commit poll must use the tested predicate');
const sandbox = {module: {exports: {}}, require, setTimeout};
vm.runInNewContext(`${source}\nmodule.exports.poll = defaultUntil;`, sandbox, {filename});
const until = sandbox.module.exports.poll;
const typed = 'UI-edit first line\nUI-edit second line';
const committed = vm.runInNewContext(`(${poll[1]})`, {typed});

test('instruction commit polls through nullable and previous canonical bodies', async () => {
  const rows = [{system_prompt: null}, {system_prompt: 'Previous body'}, {system_prompt: typed}];
  let reads = 0;
  const saved = await until(() => rows[reads++], committed, 'instruction commit', 1000);
  assert.equal(reads, 3);
  assert.equal(saved.system_prompt, typed);
});

for (const system_prompt of [null, 'Previous body']) {
  test(`an uncommitted ${JSON.stringify(system_prompt)} body times out`, async () => {
    await assert.rejects(
      until(() => ({system_prompt}), committed, 'instruction commit', 20),
      /timed out waiting for instruction commit/,
    );
  });
}

test('instruction commit requires the complete body, including the newline', () => {
  assert.equal(committed({system_prompt: typed}), true);
  assert.equal(committed({system_prompt: `Unexpected prefix\n${typed}`}), false);
  assert.equal(committed({system_prompt: `${typed}\nUnexpected suffix`}), false);
  assert.equal(committed({system_prompt: typed.replace('\n', ' ')}), false);
});
