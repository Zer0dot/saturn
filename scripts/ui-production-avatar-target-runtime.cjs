const assert = require('node:assert/strict');

async function assertAvatarTarget(page) {
  const button = page.locator('.ui-shell-header-avatar-edit');
  const snapshot = () => button.evaluate(node => {
    const rect = element => {
      const {x, y, width, height} = element.getBoundingClientRect();
      return {x, y, width, height};
    };
    const target = rect(node), avatar = rect(node.parentElement), pencil = rect(node.querySelector('svg'));
    const points = [[.5,.5],[.15,.5],[.85,.5],[.5,.15],[.5,.85],[.25,.25],[.75,.75]];
    return {target, avatar, pencil, opacity: Number(getComputedStyle(node).opacity),
      label: node.getAttribute('aria-label'),
      filled: node.querySelector('svg').getAttribute('fill') === 'currentColor',
      hittable: points.every(([x,y]) => node.contains(document.elementFromPoint(
        target.x + x * target.width, target.y + y * target.height)))};
  });
  await page.mouse.move(0, 0);
  const resting = await snapshot();
  assert.equal(resting.opacity, 0, 'pencil is hidden without hover or keyboard focus');
  assert.deepEqual(resting.target, resting.avatar, 'whole avatar is the edit target');
  assert(resting.target.width >= 32 && resting.target.height >= 32);
  assert.equal(resting.hittable, true, 'avatar center and edges are clickable');
  assert.equal(resting.label, 'Edit avatar');
  assert.equal(resting.filled, true, 'pencil silhouette overlays the picture');
  const {target, pencil} = resting;
  assert(pencil.x >= target.x && pencil.y >= target.y &&
    pencil.x + pencil.width <= target.x + target.width &&
    pencil.y + pencil.height <= target.y + target.height, 'pencil stays on the picture');
  await button.hover();
  const hovered = await snapshot();
  assert.equal(hovered.opacity, 1, 'hover reveals the pencil (positive control)');
  assert.deepEqual(hovered.target, resting.target, 'hover never moves the target');
  await page.mouse.move(0, 0);
  const left = await snapshot();
  assert.equal(left.opacity, 0, 'leaving the avatar hides the pencil again');
  // Use real Tab navigation, not a forced focus/class change, to exercise
  // :focus-visible while keeping the invisible native button keyboard reachable.
  for (let tabs = 0; tabs < 80; tabs++) {
    await page.keyboard.press('Tab');
    if (await button.evaluate(node => node === document.activeElement)) break;
  }
  assert.equal(await button.evaluate(node => node === document.activeElement), true,
    'avatar edit remains in the keyboard tab order');
  const focused = await snapshot();
  assert.equal(focused.opacity, 1, 'keyboard focus reveals the pencil without hover');
  assert.equal(await button.evaluate(node => node.matches(':focus-visible')), true);
  assert.deepEqual(focused.target, resting.target, 'keyboard focus never moves the target');
  return {...resting, hoveredOpacity:hovered.opacity, leftOpacity:left.opacity, keyboardOpacity:focused.opacity};
}

module.exports = {assertAvatarTarget};
