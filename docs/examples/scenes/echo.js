const notes = ['C4', 'D4', 'E4', 'G4', 'A4', 'C5', 'D5', 'E5'];
const semitones = [0, 2, 4, 7, 9, 12, 14, 16];
const seed = [0, 2, 3, null, 5, 4, 3, 2, 1, null, 2, 3, 4, 3, 1, null];
const saved = scene.state?.steps;
let steps =
  Array.isArray(saved) && saved.length === 16 && saved.every((n) => n === null || notes.includes(n))
    ? saved.map((n) => (n === null ? null : notes.indexOf(n)))
    : seed.slice();
let tempo = scene.state?.tempo;
if (!Number.isInteger(tempo) || tempo < 60 || tempo > 140) tempo = 94;
const score = () => steps.map((n) => notes[n] ?? null);
const save = () => scene.save({ tempo, steps: score() });
const history = [];
let cursor = -1,
  drag,
  playing = false,
  start,
  beat = -1;

// A bell-like attack with two slightly detuned overtones.
const rate = 16000;
const sounds = semitones.map((n) => {
  const omega = 2 * Math.PI * 261.6256 * 2 ** (n / 12);
  return Float32Array.from({ length: rate * 0.52 }, (_, i) => {
    const t = i / rate,
      a = omega * t;
    return (
      Math.min(1, t * 120) *
      Math.exp(-11 * t) *
      (0.25 * Math.sin(a) + 0.08 * Math.sin(2.002 * a) + 0.04 * Math.sin(3.001 * a))
    );
  });
});
function sound(n) {
  if (n !== null) scene.play(sounds[n], rate);
}
function stop() {
  playing = false;
  start = undefined;
  beat = -1;
}
function remember() {
  stop();
  history.push(steps.slice());
  if (history.length > 50) history.shift();
}
function layout({ side, width, height }) {
  const paired = scene.views.length === 2;
  const top = paired ? 36 : 70;
  return {
    controls: !paired || side === 'left',
    grid: !paired || side === 'right',
    paired,
    x: 34,
    y: top,
    w: Math.max(16, width - 48),
    h: Math.max(8, height - top - (paired ? 40 : 66)),
  };
}
function controls(view) {
  const { paired } = layout(view);
  const button = (id, text, disabled = false) => ({
    tag: 'button',
    id,
    text,
    disabled,
    style: {
      background: '#ffffff10',
      color: '#fff1e5',
      padding: '8px',
      border: 'none',
      borderRadius: '10px',
      fontSize: '12px',
    },
  });
  const row = { display: 'flex', gap: '6px', alignItems: 'center', pointerEvents: 'auto' };
  const toolbar = [
    {
      ...button('play', playing ? 'Ⅱ' : '▶'),
      label: playing ? 'Stop playback' : 'Play melody',
      style: {
        background: '#fff2db',
        color: '#30213a',
        borderRadius: '50%',
        border: 'none',
        width: '36px',
        height: '36px',
        padding: '0',
        flexShrink: '0',
      },
    },
    {
      tag: 'input',
      id: 'tempo',
      label: 'Tempo',
      type: 'range',
      min: 60,
      max: 140,
      value: tempo,
      style: { flex: '1', accentColor: '#ffb08c', marginLeft: '58px' },
    },
    button('undo', 'Undo', !history.length),
    button(
      'clear',
      'Clear',
      steps.every((n) => n === null),
    ),
  ];
  const children = [{ tag: 'div', style: row, children: toolbar }];
  if (paired && view.width < 284)
    children.push({ tag: 'div', style: { ...row, marginTop: '12px' }, children: toolbar.splice(2) });
  if (paired)
    children.push({
      tag: 'div',
      text: score()
        .map((n) => n ?? '–')
        .join('  '),
      style: {
        margin: '12px 0',
        color: '#ffb08c',
        font: view.height < 450 ? '14px/1.6 monospace' : '18px/2 monospace',
        letterSpacing: '2px',
      },
    });
  children.push({
    tag: 'div',
    style: {
      ...row,
      position: 'absolute',
      bottom: '10px',
      left: '12px',
      right: '12px',
      justifyContent: 'space-between',
    },
    children: [
      { tag: 'span', text: 'Tap to toggle · Drag to draw', style: { fontSize: '11px', color: '#e0cde8' } },
      button(
        'harmonize',
        'Harmonize',
        steps.every((n) => n === null),
      ),
    ],
  });
  scene.ui(
    {
      tag: 'div',
      style: { position: 'absolute', inset: '0', padding: '12px', pointerEvents: 'none' },
      children,
    },
    view.side,
  );
}
function draw(view) {
  const { width, height, ctx } = view;
  const layoutInfo = layout(view);
  const { x, y, w, h } = layoutInfo;
  const dx = w / 16,
    dy = h / 8;
  function glow(x, y, color) {
    const gradient = ctx.createRadialGradient(x, y, 0, x, y, Math.max(width, height) * 0.8);
    gradient.addColorStop(0, color);
    gradient.addColorStop(1, 'transparent');
    ctx.fillStyle = gradient;
    ctx.fillRect(0, 0, width, height);
  }
  ctx.fillStyle = '#1e1d35';
  ctx.fillRect(0, 0, width, height);
  glow(width * 0.9, 0, '#553852');
  glow(0, height, '#383965');
  ctx.fillStyle = '#ffefdf';
  ctx.font = '12px monospace';
  if (layoutInfo.controls) ctx.fillText(`${tempo} bpm`, 55, 34);
  if (!layoutInfo.grid) return;
  ctx.save();
  ctx.translate(x, y);
  ctx.fillStyle = '#0c082740';
  ctx.fillRect(0, 0, w, h);
  ctx.font = '11px monospace';
  for (let r = 0; r < 8; r++) {
    ctx.fillStyle = '#e9d7ff18';
    ctx.fillRect(0, r * dy, w, 1);
    ctx.fillStyle = '#cbbfd5';
    ctx.fillText(notes[7 - r], -22, (r + 0.5) * dy + 4);
  }
  for (const [i, n] of steps.entries()) {
    ctx.fillStyle = i % 4 ? '#f5daff12' : '#f5daff40';
    ctx.fillRect(i * dx, 0, 1, h);
    if (i % 4 === 0) {
      ctx.fillStyle = '#c7b6d3';
      ctx.fillText(i / 4 + 1, i * dx, h + 14);
    }
    if (i === beat || i === cursor) {
      ctx.fillStyle = i === beat ? '#ffeabf25' : '#f2dcff12';
      ctx.fillRect(i * dx, 0, dx, h);
      ctx.fillStyle = i === beat ? '#fff' : '#ffb08c';
      ctx.fillRect(i * dx, 0, 2, h);
    }
    if (n === null) continue;
    const top = (7.1 - n) * dy;
    const gradient = ctx.createLinearGradient(0, top, 0, top + 0.8 * dy);
    gradient.addColorStop(0, '#ffe9bf');
    gradient.addColorStop(1, '#ff946e');
    ctx.fillStyle = i === beat ? '#fff' : gradient;
    ctx.shadowColor = '#ff906680';
    ctx.shadowBlur = 16;
    ctx.beginPath();
    ctx.roundRect((i + 0.06) * dx, top, 0.88 * dx, 0.8 * dy, 6);
    ctx.fill();
    ctx.shadowBlur = 0;
  }
  ctx.restore();
}
let previous,
  previousUI,
  lastSound = -Infinity;
scene.frame = (time) => {
  if (playing) {
    start ??= time;
    const next = Math.floor(((time - start) * tempo) / 30);
    if (next >= 16) stop();
    else if (next !== beat) {
      beat = next;
      sound(steps[beat]);
    }
  }
  const uiKey = JSON.stringify([
    playing,
    steps,
    !!history.length,
    ...scene.views.map((v) => [v.width, v.height, v.dpr]),
  ]);
  const key = `${uiKey},${tempo},${beat},${cursor}`;
  if (previous === key) return;
  for (const v of scene.views) {
    if (uiKey !== previousUI && layout(v).controls) controls(v);
    draw(v);
  }
  previous = key;
  previousUI = uiKey;
};
scene.input = (e) => {
  if (e.type === 'control') {
    if (e.id === 'play') {
      if (playing) stop();
      else playing = true;
      return;
    }
    if (e.id === 'harmonize') {
      scene.propose(
        'Harmonize',
        `Melody for harmonization · ${tempo} bpm · eighth notes (– = rest): ${score()
          .map((n) => n ?? '–')
          .join(' ')}`,
      );
      return;
    }
    stop();
    if (e.id === 'undo' && history.length) steps = history.pop();
    if (e.id === 'clear') {
      remember();
      steps.fill(null);
    }
    if (e.id === 'tempo') tempo = e.value;
    save();
    return;
  }
  const view = scene.views.find((v) => v.side === e.side);
  if (!view || !layout(view).grid) return;
  if (e.type === 'keydown') {
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      cursor = Math.max(0, Math.min(15, cursor + (e.key === 'ArrowLeft' ? -1 : 1)));
      return;
    }
    if (!['ArrowUp', 'ArrowDown', 'Delete', 'Backspace', 'Enter', ' '].includes(e.key)) return;
    remember();
    cursor = Math.max(0, cursor);
    const n = steps[cursor];
    steps[cursor] =
      e.key === 'ArrowUp'
        ? Math.min(7, (n ?? -1) + 1)
        : e.key === 'ArrowDown'
          ? Math.max(0, (n ?? 8) - 1)
          : ['Enter', ' '].includes(e.key) && n === null
            ? 3
            : null;
    sound(steps[cursor]);
    save();
    return;
  }
  if (e.type === 'pointerup' || e.type === 'pointercancel') {
    if (drag) save();
    drag = null;
    return;
  }
  if (e.type !== 'pointerdown' && !(drag && e.type === 'pointermove')) return;
  const { x, y, w, h } = layout(view);
  const column = Math.max(0, Math.min(15, Math.floor(((e.x - x) * 16) / w)));
  const pitch = 7 - Math.max(0, Math.min(7, Math.floor(((e.y - y) * 8) / h)));
  if (e.type === 'pointerdown') {
    if (e.x < x || e.x > x + w || e.y < y || e.y > y + h) return;
    remember();
    steps[column] = steps[column] === pitch ? null : pitch;
  } else {
    if (drag.column === column && drag.pitch === pitch) return;
    const delta = column - drag.column;
    for (let i = 1; i < Math.abs(delta); i++)
      steps[drag.column + Math.sign(delta) * i] = Math.round(
        drag.pitch + ((pitch - drag.pitch) * i) / Math.abs(delta),
      );
    steps[column] = pitch;
  }
  cursor = column;
  drag = { column, pitch };
  if (performance.now() - lastSound >= 55) {
    sound(steps[column]);
    lastSound = performance.now();
  }
};
