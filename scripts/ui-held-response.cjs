// Delay an actual upstream response; drain handlers before removing interception.
module.exports.holdRealResponse = async (page, pattern, matches) => {
  let release, captured = false, consumed = false, finishing;
  const held = new Promise(resolve => { release = resolve; });
  const active = new Set(), failures = [];
  const handler = route => {
    const task = (async () => {
      if (consumed || !matches(route.request())) return route.continue();
      consumed = true;
      const response = await route.fetch();
      captured = true;
      await held;
      await route.fulfill({response});
    })().catch(error => { failures.push(error); });
    active.add(task);
    task.then(() => active.delete(task));
    return task;
  };
  await page.route(pattern, handler);
  return {
    captured: () => captured,
    release: () => {
      if (!finishing) finishing = (async () => {
        release();
        while (active.size) await Promise.all([...active]);
        await page.unroute(pattern, handler);
        if (failures.length) throw failures[0];
      })();
      return finishing;
    },
  };
};
