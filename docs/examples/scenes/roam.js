const cafes = [
  {
    name: 'Fern',
    x: 0.19,
    y: 0.56,
    walk: 4,
    color: '#396e50',
    note: 'Garden patio · Slow mornings',
    turns: ['Head north on Oak Ave', 'Turn left at the park', 'Fern is at the far corner'],
  },
  {
    name: 'Daylight',
    x: 0.445,
    y: 0.33,
    walk: 6,
    color: '#a94220',
    note: 'Sunny windows · Vinyl',
    turns: ['Head north on Oak Ave', 'Turn right at the park', 'Turn left toward Daylight'],
  },
  {
    name: 'Onda',
    x: 0.815,
    y: 0.61,
    walk: 9,
    color: '#3d6495',
    note: 'Canal views · Lively',
    turns: ['Cross the Elm St bridge', 'Turn left along the canal', 'Turn right toward Onda'],
  },
];
let selected = cafes.find((c) => c.name === scene.state?.cafe) ?? cafes[1];

function neighborhood(ctx, w, h) {
  let seed = 753;
  const random = () => (seed = (16807 * seed) % 2147483647) / 2147483647;
  function box(x, y, width, height, fill, radius = 1) {
    ctx.fillStyle = fill;
    ctx.beginPath();
    ctx.roundRect(x, y, width, height, radius);
    ctx.fill();
  }
  function tree(x, y, r) {
    box(x - r + 2, y - r + 3, 2 * r, 2 * r, '#64815639', r);
    box(x - r, y - r, 2 * r, 2 * r, '#7eaf73', r);
    box(x - r, y - r, 1.7 * r, 1.7 * r, random() > 0.6 ? '#b4cf83' : '#9ac883', r);
  }
  function label(x, y, name, vertical = false) {
    ctx.save();
    ctx.translate(x, y);
    if (vertical) ctx.rotate(-Math.PI / 2);
    ctx.font = 'bold 9px sans-serif';
    ctx.textAlign = 'center';
    ctx.fillStyle = name === 'CANAL' ? '#458792' : '#958b79';
    ctx.fillText(name, 0, 3);
    ctx.restore();
  }
  function block(x, y, b, d, park) {
    if (park) {
      box(x, y, b, d, '#cde3ae', 5);
      ctx.strokeStyle = '#f4f2cc';
      ctx.lineWidth = 3;
      ctx.beginPath();
      ctx.moveTo(x, y + d * 0.8);
      ctx.lineTo(x + b, y + d * 0.2);
      ctx.moveTo(x, y + 3);
      ctx.lineTo(x + b, y + d - 3);
      ctx.stroke();
      for (let t = 0; t < (b * d) / 280; t++) tree(x + random() * b, y + random() * d, 3 + 4 * random());
      return;
    }
    box(x, y, b, d, '#f3ebda', 4);
    for (const row of [0, 1]) {
      let a = x + 3;
      while (a < x + b - 8) {
        const length = Math.min(7 + 23 * random(), x + b - a - 3),
          height = d * (0.19 + random() * 0.22),
          top = row ? y + d - height - 4 : y + 3;
        box(a + 1, top + 2, length, height, '#dacbb5');
        box(a, top, length, height, random() < 0.2 ? '#efd3b7' : '#e7dccb');
        a += length + 2;
      }
    }
    if (random() > 0.3) tree(x + random() * b, y + d * 0.51, 3 + 2 * random());
  }
  const xs = [-0.45, -0.14, 0.055, 0.19, 0.34, 0.445, 0.55, 0.715, 0.815, 0.965, 1.18, 1.45].map(
    (x) => x * w,
  );
  const ys = [-0.55, -0.28, -0.08, 0.105, 0.33, 0.56, 0.8, 1.04, 1.28, 1.55].map((y) => y * h);
  for (let i = 1; i < xs.length; i++)
    for (let j = 1; j < ys.length; j++) {
      if (i === 7) continue;
      const b = xs[i] - xs[i - 1],
        d = ys[j] - ys[j - 1];
      const park = (i === 3 && j >= 6) || (i === 9 && j === 4) || (i === 5 && j === 3);
      const cols = Math.ceil(b / 150),
        rows = Math.ceil(d / 110);
      for (let col = 0; col < cols; col++)
        for (let row = 0; row < rows; row++) {
          block(
            xs[i - 1] + (col * b) / cols + 6,
            ys[j - 1] + (row * d) / rows + 6,
            b / cols - 12,
            d / rows - 12,
            park,
          );
        }
    }
  const left = w * 0.55 + 5,
    right = w * 0.715 - 5,
    canal = right - left;
  box(left, -h, canal, 3 * h, '#a5dfe2');
  for (let i = 0; i < (canal * h) / 360; i++)
    box(left + random() * (canal - 12), random() * h * 1.5 - h * 0.25, 4 + random() * 9, 1.6, '#d0f3f5');
  for (const y of [0.33 * h, 0.8 * h]) {
    box(left - 3, y - 8, canal + 6, 18, '#7f9a9880');
    box(left - 3, y - 9, canal + 6, 18, '#e6ddc8');
    box(left - 6, y - 6, canal + 12, 12, '#fffcf5');
  }
  for (const [x, y] of [
    [0.32, 0.1],
    [0.36, 0.61],
    [0.7, 0.91],
  ]) {
    ctx.save();
    ctx.translate(left + canal * x, y * h);
    ctx.rotate(0.12);
    box(-3, -9, 9, 19, '#689fa6', 5);
    box(-4, -11, 8, 20, '#fffef9', 5);
    box(-3, -4, 6, 9, '#cf7551', 2);
    ctx.restore();
  }
  for (let y = -0.4 * h; y < 1.4 * h; y += 14)
    if (ys.every((v) => Math.abs(v - y) > 10)) {
      tree(left - 2, y, 4);
      tree(right + 2, y, 4);
    }
  label(right - 10, 0.55 * h, 'CANAL', true);
  label(0.19 * w, 0.8 * h, 'ELM ST');
  label(0.965 * w, 0.65 * h, 'MARKET ST', true);
  if (w > 490) {
    label(0.078 * w, 0.33 * h, 'PINE ST');
    label(0.34 * w, 0.23 * h, 'OAK AVE', true);
  }
  ctx.beginPath();
  ctx.moveTo(0.34 * w, 0.8 * h);
  const route =
    selected === cafes[2]
      ? [
          [0.715, 0.8],
          [0.715, 0.56],
        ]
      : [[0.34, 0.56]];
  for (const [x, y] of [...route, [selected.x, 0.56], [selected.x, selected.y]]) ctx.lineTo(x * w, y * h);
  ctx.lineCap = ctx.lineJoin = 'round';
  for (const [color, size] of [
    ['white', 10],
    ['#5264e7', 5],
  ]) {
    ctx.strokeStyle = color;
    ctx.lineWidth = size;
    ctx.stroke();
  }
  for (const [color, r] of [
    ['#586fff55', 16],
    ['white', 10],
    ['#4562fb', 7],
  ]) {
    box(w * 0.34 - r, h * 0.8 - r, 2 * r, 2 * r, color, r);
  }
}

function pin(ctx, x, y, active) {
  ctx.save();
  ctx.translate(x, y);
  const color = active ? '#a94220' : '#fffefa';
  ctx.shadowColor = '#563e2855';
  ctx.shadowBlur = 6;
  ctx.shadowOffsetY = 3;
  ctx.fillStyle = color;
  ctx.strokeStyle = 'white';
  ctx.lineWidth = 2;
  ctx.rotate(Math.PI / 4);
  ctx.beginPath();
  const r = active ? 20 : 17;
  ctx.roundRect(-r, -r, r * 2, r * 2, [r, r, 3, r]);
  ctx.fill();
  ctx.stroke();
  ctx.rotate(-Math.PI / 4);
  ctx.shadowColor = 'transparent';
  ctx.strokeStyle = ctx.fillStyle = active ? 'white' : '#522f22';
  ctx.beginPath();
  ctx.roundRect(-9, -4, 15, 11, [1, 1, 6, 6]);
  ctx.fill();
  ctx.beginPath();
  ctx.arc(6, 0, 4, -Math.PI / 2, Math.PI / 2);
  for (const dx of [-5, -2, 1]) {
    ctx.moveTo(dx, -6);
    ctx.lineTo(dx, -9);
  }
  ctx.moveTo(-9, 9);
  ctx.lineTo(7, 9);
  ctx.stroke();
  ctx.restore();
}

function draw({ ctx, side, width, height }) {
  const paired = scene.views.length === 2;
  const list = paired && side === 'left';
  const footer = paired ? 0 : 70;
  const w = Math.max(175, width),
    h = Math.max(120, height - footer);
  const children = [];
  if (list) {
    children.push({ tag: 'strong', text: 'Coffee walk', style: { fontSize: '22px', margin: '4px 0' } });
    for (const cafe of cafes) {
      const active = selected === cafe;
      children.push({
        tag: 'button',
        id: cafe.name,
        pressed: active,
        label: `${cafe.name}, ${cafe.walk} minute walk, ${cafe.note}`,
        style: {
          background: active ? cafe.color : 'white',
          border: `1px solid ${active ? cafe.color : '#dfd5c6'}`,
          borderRadius: '14px',
          padding: height < 430 ? '8px' : '14px',
          textAlign: 'left',
          color: active ? 'white' : cafe.color,
          margin: '5px 0',
          flex: '1 0 auto',
        },
        children: [
          {
            tag: 'div',
            style: { display: 'flex', alignItems: 'center', justifyContent: 'space-between' },
            children: [
              { tag: 'strong', text: cafe.name, style: { fontSize: '17px' } },
              {
                tag: 'span',
                text: `${active ? '✓  ' : ''}${cafe.walk} min`,
                style: { fontWeight: '600', fontSize: '13px' },
              },
            ],
          },
          ...(height < 430
            ? []
            : [
                {
                  tag: 'div',
                  text: cafe.note,
                  style: { margin: '6px 0 0', color: active ? 'white' : '#645542' },
                },
              ]),
        ],
      });
    }
    if (height >= (width < 280 ? 720 : 570))
      children.push({
        tag: 'div',
        live: true,
        style: { margin: '16px 6px' },
        children: [
          { tag: 'strong', text: `Walk to ${selected.name}`, style: { fontSize: '16px' } },
          ...selected.turns.map((text, i) => ({
            tag: 'div',
            style: { display: 'flex', alignItems: 'center', gap: '10px', marginTop: '10px' },
            children: [
              {
                tag: 'span',
                text: String(i + 1),
                style: {
                  flex: '0 0 24px',
                  textAlign: 'center',
                  borderRadius: '50%',
                  lineHeight: '24px',
                  fontSize: '12px',
                  fontWeight: '600',
                  background: '#e8ebff',
                  color: '#3545ba',
                },
              },
              { tag: 'span', text, style: { fontSize: '14px' } },
            ],
          })),
        ],
      });
    children.push(vibeButton());
  } else {
    const angle = -Math.min(0.17, (0.19 * h) / w, (0.19 * w) / h);
    ctx.fillStyle = '#fffcf5';
    ctx.fillRect(0, 0, width, height);
    ctx.save();
    ctx.translate(w / 2, h / 2);
    ctx.rotate(angle);
    ctx.translate(-w / 2, -h / 2);
    neighborhood(ctx, w, h);
    ctx.restore();
    for (const cafe of cafes) {
      const dx = w * (cafe.x - 0.5),
        dy = h * (cafe.y - 0.5);
      const x = w / 2 + dx * Math.cos(angle) - dy * Math.sin(angle);
      const y = Math.max(54, h / 2 + dx * Math.sin(angle) + dy * Math.cos(angle) - 24);
      const active = selected === cafe;
      pin(ctx, x, y, active);
      children.push({
        tag: 'button',
        id: cafe.name,
        pressed: active,
        label: `${cafe.name}, ${cafe.walk} minute walk`,
        style: {
          position: 'absolute',
          left: `${x}px`,
          top: `${y - 50}px`,
          transform: 'translateX(-50%)',
          height: '76px',
          width: 'max-content',
          whiteSpace: 'nowrap',
          background: 'transparent',
          border: 'none',
          padding: '0',
          display: 'flex',
          alignItems: 'flex-start',
        },
        children: [
          {
            tag: 'span',
            text: w < 390 ? cafe.name : `${cafe.name} · ${cafe.walk} min`,
            style: {
              color: active ? 'white' : '#522f22',
              background: active ? '#a94220' : '#fffefa',
              padding: w < 250 ? '4px' : '5px 8px',
              boxShadow: '0 3px 6px #563e2838',
              borderRadius: '8px',
              fontSize: w < 250 ? '11px' : '13px',
              fontWeight: '600',
            },
          },
        ],
      });
    }
  }
  if (footer)
    children.push({
      tag: 'div',
      style: {
        position: 'absolute',
        bottom: '0',
        left: '0',
        right: '0',
        display: 'flex',
        gap: '8px',
        alignItems: 'center',
        justifyContent: 'space-between',
        padding: '0 12px',
        height: `${footer}px`,
        background: '#fffefa',
        boxShadow: '0 -3px 10px #563e2814',
      },
      children: [
        {
          tag: 'div',
          children: [
            {
              tag: 'strong',
              text: `${selected.name} · ${selected.walk} min`,
              style: { color: selected.color, fontSize: '16px' },
            },
            { tag: 'div', text: selected.note, style: { fontSize: '12px', margin: '4px 0 0' } },
          ],
        },
        vibeButton(),
      ],
    });
  scene.ui(
    {
      tag: 'div',
      style: {
        position: 'absolute',
        inset: '0',
        color: '#514638',
        display: 'flex',
        flexDirection: 'column',
        background: list ? '#fffefa' : 'transparent',
        padding: list ? '12px' : '0',
        overflow: 'auto',
      },
      children,
    },
    side,
  );
}

let previous;
scene.frame = () => {
  const key = JSON.stringify([
    selected.name,
    ...scene.views.map((v) => [v.side, v.width, v.height, v.dpr]),
  ]);
  if (key === previous) return;
  previous = key;
  for (const view of scene.views) draw(view);
};
scene.input = (e) => {
  if (e.type !== 'control') return;
  const cafe = cafes.find((c) => c.name === e.id);
  if (cafe) {
    selected = cafe;
    scene.save({ cafe: cafe.name });
  }
  if (e.id === 'vibe')
    scene.propose(
      'Get the vibe',
      `What's the vibe at ${selected.name} (${selected.note}, ${selected.walk} minutes away) on this fictional coffee walk?`,
    );
};
function vibeButton() {
  return {
    tag: 'button',
    id: 'vibe',
    text: 'Get the vibe',
    style: {
      background: '#a94220',
      color: 'white',
      padding: '10px',
      borderRadius: '20px',
      border: 'none',
      fontSize: '13px',
      minWidth: '102px',
    },
  };
}
