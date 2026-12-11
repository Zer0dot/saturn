const assert = require('node:assert/strict');

function installLabelSampler({groupSelector, labelSelector, expandedSelector, minimizedSelector}) {
  const state = {frames:[], stopped:false};
  window.__controlsLabelSamples = state;
  const sample = at => {
    if (state.stopped || state.frames.length >= 2400) return;
    const group = [...document.querySelectorAll(groupSelector)].at(-1);
    const labels = [...(group?.querySelectorAll(labelSelector) || [])].flatMap(node => {
      const style = getComputedStyle(node);
      if (style.display === 'none' || style.visibility === 'hidden') return [];
      return [{text:node.textContent.trim(), y:style.transform === 'none' ? 0 : new DOMMatrixReadOnly(style.transform).m42,
        opacity:Number(style.opacity)}];
    });
    const ids = selector => [...document.querySelectorAll(selector)].map(node => node.dataset.requestId);
    const minimized = Number(document.querySelector(minimizedSelector)?.textContent || 0);
    state.frames.push({at, labels, expanded:ids(expandedSelector), minimized});
    requestAnimationFrame(sample);
  };
  requestAnimationFrame(sample);
}

function validateLabelSamples(frames, {labels, fallbacks, reduced=false, minimizedId, questionCount}) {
  assert(Array.isArray(frames) && frames.length > 3, 'actual animation frames required');
  assert(frames.every(frame => Number.isFinite(frame.at) && Array.isArray(frame.labels)), 'malformed samples');
  const seen = frames.flatMap(frame => frame.labels.map(row => row.text));
  for (const text of labels) assert(seen.includes(text), 'live label not observed: ' + text);
  assert(fallbacks.some(text => seen.includes(text)), 'latest status-bearing fallback not observed');
  for (const row of frames.flatMap(frame => frame.labels)) {
    assert(Number.isFinite(row.y) && Number.isFinite(row.opacity), 'computed transform and opacity required');
    assert(row.text.endsWith('…'), 'inline label needs a trailing ellipsis');
    assert(!/sleep 3|api_key|synthetic-controls|"command"|"query"/i.test(row.text), 'raw arguments leaked into inline hint');
  }
  if (reduced) {
    assert(frames.every(frame => frame.labels.length <= 1), 'reduced motion must show only the latest label');
    assert(frames.flatMap(frame => frame.labels).every(row => Math.abs(row.y) < 0.01 && row.opacity === 1),
      'reduced motion must be actually static');
    return;
  }
  const span = (rows, key) => Math.max(...rows.map(row => row[key])) - Math.min(...rows.map(row => row[key]));
  for (let index=1; index<labels.length; index++) {
    const [oldText, newText] = labels.slice(index-1,index+1);
    const overlap = frames.filter(frame => frame.labels.some(row => row.text === oldText)
      && frame.labels.some(row => row.text === newText));
    assert(overlap.length >= 3, 'old and new labels must actually coexist during replacement');
    assert(overlap.every(frame => frame.minimized === questionCount && !frame.expanded.includes(minimizedId)),
      'the same pending request must stay minimized throughout replacement');
    const old = overlap.map(frame => frame.labels.find(row => row.text === oldText));
    const next = overlap.map(frame => frame.labels.find(row => row.text === newText));
    assert(span(old,'y') > 0.5 && span(next,'y') > 0.5, 'both labels must actually move');
    assert(span(old,'opacity') > 0.1 && span(next,'opacity') > 0.1, 'both labels must actually fade');
    assert(old.at(-1).y < old[0].y && old.at(-1).opacity < old[0].opacity, 'old label must move up and fade out');
    assert(next[0].y > 0 && next.at(-1).y < next[0].y && next.at(-1).opacity > next[0].opacity,
      'new label must move up from below and fade in');
  }
}

function validateDeclinePosts(posts, {agentId, callbackId}) {
  const selected = posts.filter(row => row.path === `/api/v1/agents/${agentId}/priority`
    && row.body?.callback_id === callbackId);
  assert.equal(selected.length, 1, 'refusal sends exactly one selected-callback POST');
  assert.equal(selected[0].body.payload, 'User declined to answer.', 'legacy decline must not be a fabricated answer');
}

module.exports = {installLabelSampler, validateLabelSamples, validateDeclinePosts};
