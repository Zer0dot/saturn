const assert = require('node:assert/strict');

async function assertComposerGrowth({page, until, receipt}) {
  const input = page.locator('.cv-composer-text');
  const port = page.locator('.cv-transcript');
  const jump = page.locator('.cv-jump button');
  const settle = () => page.evaluate(() => new Promise(resolve =>
    requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const snapshot = () => port.evaluate(node => {
    const boundary = node.getBoundingClientRect();
    const anchor = [...node.querySelectorAll('[data-entry-id]')]
      .find(entry => entry.getBoundingClientRect().bottom > boundary.top);
    const composer = document.querySelector('.cv-composer').getBoundingClientRect();
    return {top: node.scrollTop, max: node.scrollHeight - node.clientHeight,
      height: composer.height, bottom: composer.bottom, viewport: innerHeight,
      anchor: anchor?.dataset.entryId,
      offset: anchor?.getBoundingClientRect().top - boundary.top};
  });
  const following = async label => {
    await settle();
    const state = await snapshot();
    assert(state.max > 300, 'fixture has scrollable canonical history');
    assert(state.max - state.top <= 1, `${label}: latest remains visible`);
    assert.equal(await jump.count(), 0, `${label}: no false Jump to latest`);
    assert(state.bottom <= state.viewport, `${label}: composer stays in viewport`);
    receipt.push({label, ...state});
    return state;
  };
  if (await jump.count()) await jump.click();
  await until(() => snapshot(), state => state.max - state.top <= 1,
    'composer-growth following precondition');
  await input.fill('First line');
  const single = await following('composer-single-line');
  let typedWrap = false;
  for (let index = 0; index < 160; index++) {
    await input.pressSequentially(' typing words'[index % 13]);
    const state = await following('composer-typed-wrap-' + index);
    if (state.height > single.height + 1) {
      typedWrap = true;
      assert(Math.abs(state.bottom - single.bottom) <= 1, 'typing grows upward at the wrap boundary');
      break;
    }
  }
  assert(typedWrap, 'actual typing crosses from the first line to the second');
  await input.fill('First line');
  await following('composer-before-hard-break');
  await input.press('Shift+Enter');
  const second = await following('composer-second-line');
  assert(second.height > single.height, 'second line grows composer upward');
  assert(Math.abs(second.bottom - single.bottom) <= 1, 'bottom edge stays fixed');
  for (const character of 'second line') {
    await input.pressSequentially(character);
    const state = await following('composer-second-line-' + character);
    assert(Math.abs(state.height - second.height) <= 1, 'typing does not jitter height');
  }
  await input.fill('Soft wrapping composer text. '.repeat(15));
  const wrapped = await following('composer-soft-wrap');
  assert(wrapped.height > second.height, 'soft wrapping grows beyond two lines');
  for (const character of ' more') {
    await input.pressSequentially(character);
    await following('composer-soft-wrap-' + character);
  }
  await input.fill('First line\nSecond line');
  await following('composer-shrink-to-two-lines');
  for (let index = 0; index < 13; index++) {
    await input.press('Backspace');
    await following('composer-backspace-' + index);
  }
  await port.evaluate(node => {
    node.scrollTop = (node.scrollHeight - node.clientHeight) / 2;
    node.dispatchEvent(new Event('scroll'));
  });
  await jump.waitFor();
  await settle();
  const reading = await snapshot();
  assert(reading.max - reading.top > 100, 'deliberate scrollback precondition');
  for (const text of ['First line\nSecond line', 'First line\nSecond line typed', 'Short', 'Shorter']) {
    await input.fill(text);
    await settle();
    const state = await snapshot();
    assert.equal(await jump.count(), 1, 'scrollback remains deliberate reading');
    assert.equal(state.anchor, reading.anchor, 'same canonical reading entry');
    assert(Math.abs(state.offset - reading.offset) <= 2, 'reading offset stays fixed');
    assert(Math.abs(state.top - reading.top) <= 2, 'composer does not move scrollback');
    receipt.push({label: 'composer-reading-' + text, ...state});
  }
  await jump.click();
  await input.fill('');
  await following('composer-cleared');
}

module.exports = {assertComposerGrowth};
