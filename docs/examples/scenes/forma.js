const shades = ['Dome', 'Cone', 'Disc'];
const colors = ['Persimmon', 'Butter', 'Pine', 'Ink', 'Ivory', 'Sky'];
const paints = [
  [236, 72, 26],
  [246, 205, 98],
  [48, 105, 84],
  [50, 51, 57],
  [223, 214, 193],
  [100, 155, 196],
];
const metals = ['Steel', 'Brass', 'Graphite'];
const { sin, cos, min, max, PI, pow } = Math;
const original = { shade: shades[0], lacquer: colors[0], hardware: metals[0] };
const choices = { shade: shades, lacquer: colors, hardware: metals };
let design = Object.keys(choices).every((k) => choices[k].includes(scene.state?.[k]))
  ? scene.state
  : original;
let yaw = Number.isFinite(design.yaw) ? design.yaw : 0.59;
let pitch = Number.isFinite(design.pitch) ? min(1.15, max(0.04, design.pitch)) : 0.23;
let comparing = false,
  drag;
const title = (m) => `${m.shade} · ${m.lacquer} · ${m.hardware}`;
const save = () => scene.save({ ...design, yaw, pitch });

function layout({ side, width, height }) {
  if (scene.views.length === 2)
    return { stage: side === 'right', controls: side === 'left', w: width, h: height };
  const wide = width >= 480;
  return {
    stage: true,
    controls: true,
    wide,
    w: wide ? width - min(300, max(214, width * 0.32)) : width,
    h: wide ? height : max(110, height - (height < 320 ? 116 : 176)),
  };
}

function interfaceFor(view, model) {
  const { stage, controls, w, h, wide } = layout(view);
  const compact = controls && stage && !wide;
  const tiny = compact && view.height < 320;
  const children = [];
  const row = { display: 'flex', gap: '6px', alignItems: 'center' };
  function button(id, text, active = false, style = {}) {
    return {
      tag: 'button',
      id,
      text,
      style: {
        background: active ? '#292621' : '#ffffff99',
        color: active ? '#fff' : '#292621',
        border: '1px solid #30260e24',
        padding: tiny ? '2px' : '6px',
        borderRadius: '9px',
        fontSize: tiny || view.width < 220 ? '11px' : '12px',
        pointerEvents: 'auto',
        ...style,
      },
    };
  }
  if (stage && h >= 160) {
    children.push({
      tag: 'div',
      style: {
        ...row,
        position: 'absolute',
        left: '10px',
        top: '8px',
        width: `${w - 20}px`,
        justifyContent: 'space-between',
      },
      children: [
        { tag: 'strong', text: title(model), live: true, style: { fontSize: '12px' } },
        button('center', 'Reset view'),
      ],
    });
    if (h >= 185)
      children.push({
        tag: 'div',
        text: '↔  Drag to rotate',
        style: {
          position: 'absolute',
          top: `${h - 24}px`,
          width: `${w}px`,
          textAlign: 'center',
          fontSize: '11px',
          color: '#645f58',
        },
      });
  }
  if (controls) {
    const groups = [];
    if (!compact) groups.push({ tag: 'strong', text: 'Design', style: { fontSize: '20px' } });
    for (const [key, values] of Object.entries(choices)) {
      const lacquer = key === 'lacquer';
      if (!compact)
        groups.push({
          tag: 'div',
          text: key + (lacquer ? ' · ' + model[key] : ''),
          style: { textTransform: 'capitalize', fontWeight: '600', fontSize: '13px' },
        });
      groups.push({
        tag: 'div',
        style: { ...row, justifyContent: 'space-between' },
        children: values.map((option, i) => {
          const active = option === model[key];
          if (lacquer)
            return {
              ...button(option, '', false, {
                padding: '0',
                width: tiny ? '21px' : '32px',
                aspectRatio: '1',
                background: `rgb(${paints[i]})`,
                borderRadius: '50%',
                border: '3px solid #f7f6f2',
                boxShadow: active ? '0 0 0 1.5px #292621' : 'inset 0 1px 3px #0002',
              }),
              label: option,
            };
          return button(option, option, active, { flex: '1', padding: tiny ? '2px' : '7px 1px' });
        }),
      });
    }
    groups.push({
      tag: 'div',
      style: row,
      children: [
        button('compare', comparing ? 'Current' : 'Original', comparing, { flex: '1' }),
        button('keep', 'Keep design', true, { flex: '1.5', whiteSpace: 'nowrap' }),
      ],
    });
    children.push({
      tag: 'div',
      style: {
        position: 'absolute',
        top: compact ? `${h}px` : '0',
        left: wide ? `${w}px` : '0',
        right: '0',
        bottom: '0',
        pointerEvents: 'auto',
        overflow: 'auto',
        padding: tiny ? '6px 14px' : compact ? '8px 14px' : '14px',
        background: '#f7f6f2',
        display: 'flex',
        flexDirection: 'column',
        gap: tiny ? '4px' : compact ? '6px' : '12px',
      },
      children: groups,
    });
  }
  scene.ui(
    {
      tag: 'div',
      style: { position: 'absolute', inset: '0', pointerEvents: 'none', color: '#292621' },
      children,
    },
    view.side,
  );
}

scene.input = (e) => {
  if (e.type === 'control') {
    for (const [key, values] of Object.entries(choices))
      if (values.includes(e.id)) {
        design = { ...(comparing ? original : design), [key]: e.id };
        comparing = false;
        save();
        return;
      }
    if (e.id === 'compare') comparing = !comparing;
    if (e.id === 'center') {
      yaw = 0.59;
      pitch = 0.23;
      save();
    }
    if (e.id === 'keep') {
      if (comparing) {
        design = original;
        comparing = false;
        save();
      }
      scene.propose(
        'Keep design',
        `Reading lamp selection: ${design.shade} shade, ${design.lacquer} lacquer and ${design.hardware} hardware.`,
      );
    }
    return;
  }
  const view = scene.views.find((v) => v.side === e.side);
  if (!view || !layout(view).stage) return;
  function rotate(dx, dy) {
    yaw += dx;
    pitch = min(1.15, max(0.04, pitch + dy));
  }
  if (e.type === 'pointerdown') drag = e;
  if (e.type === 'pointermove' && drag) {
    rotate((e.x - drag.x) * 0.018, (e.y - drag.y) * 0.008);
    drag = e;
  }
  if (e.type === 'pointerup' || e.type === 'pointercancel') {
    drag = null;
    save();
  }
  if (e.type === 'keydown' && e.key.startsWith('Arrow')) {
    rotate(
      { ArrowLeft: -0.22, ArrowRight: 0.22 }[e.key] || 0,
      { ArrowUp: 0.1, ArrowDown: -0.1 }[e.key] || 0,
    );
    save();
  }
};

const buffer = new OffscreenCanvas(1, 1);
const ctx = buffer.getContext('2d', { willReadFrequently: true });
let previous, previousUI;
scene.frame = () => {
  const model = comparing ? original : design;
  const uiKey = JSON.stringify([
    title(model),
    comparing,
    ...scene.views.map((v) => [v.width, v.height, v.dpr]),
  ]);
  const key = `${uiKey},${yaw},${pitch},${!!drag}`;
  if (key === previous) return;
  for (const view of scene.views) {
    const { w, h, stage } = layout(view);
    if (!stage || !w || !h) continue;
    const scale = min(drag ? 1 : 2, Math.sqrt((drag ? 200000 : 1500000) / (w * h)));
    buffer.width = max(1, Math.round(w * scale));
    buffer.height = max(1, Math.round(h * scale));
    draw(shades.indexOf(model.shade), colors.indexOf(model.lacquer), metals.indexOf(model.hardware));
    view.ctx.drawImage(buffer, 0, 0, w, h);
  }
  if (previousUI !== uiKey) for (const view of scene.views) interfaceFor(view, model);
  previousUI = uiKey;
  previous = key;
};

function draw(shade, paint, metal) {
  const w = buffer.width,
    h = buffer.height;
  const paper = ctx.createRadialGradient(w * 0.2, h * 0.72, 1, w * 0.2, h * 0.72, max(w, h));
  paper.addColorStop(0, '#fffdf5');
  paper.addColorStop(0.48, '#efede5');
  paper.addColorStop(1, '#e0ded7');
  ctx.fillStyle = paper;
  ctx.fillRect(0, 0, w, h);
  const s = min(w / 3.36, h / 4.5),
    c = cos(yaw),
    a = sin(yaw),
    u = cos(pitch),
    v = sin(pitch),
    ox = w * 0.51,
    oy = h * 0.49;
  function project(x, y, z) {
    let d = z * c - x * a;
    return [ox + s * (c * x + a * z), oy + s * ((1.54 - y) * u + d * v), d * u + (y - 1.54) * v];
  }
  const [bx, by] = project(0.2, 0, 0);
  function wash(x, y, rx, ry, col) {
    ctx.save();
    ctx.translate(x, y);
    ctx.scale(rx * s, ry * s);
    let g = ctx.createRadialGradient(0, 0, 0, 0, 0, 1);
    g.addColorStop(0, col);
    g.addColorStop(1, 'transparent');
    ctx.fillStyle = g;
    ctx.fillRect(-1, -1, 2, 2);
    ctx.restore();
  }
  if (v > 0) {
    wash(bx - 0.87 * s, by, 1.9, 0.6, '#ffe5a3a0');
    wash(bx + s * 0.55, by, 1.96, 0.26 + v, '#53402d63');
    wash(bx, by, 1.19, 0.068 + v, '#221306fb');
    wash(bx, by, 1.05, 0.036 + v, '#20130afb');
  }
  const img = ctx.getImageData(0, 0, w, h),
    rgba = img.data,
    depth = new Float32Array(w * h).fill(-100);
  // Interpolate color and depth in screen space, keeping the nearest surface.
  function tri(A, B, C) {
    let x = A[0],
      y = A[1],
      dx = B[0] - x,
      dy = B[1] - y,
      ex = C[0] - x,
      ey = C[1] - y,
      D = dx * ey - dy * ex;
    if (!D) return;
    dx /= D;
    dy /= D;
    ex /= D;
    ey /= D;
    let i0 = max(0, Math.ceil(min(x, B[0], C[0]))),
      i1 = min(w - 1, max(x, B[0], C[0])),
      j1 = min(h - 1, max(y, B[1], C[1]));
    for (let j = max(0, Math.ceil(min(y, B[1], C[1]))); j <= j1; j++)
      for (let i = i0; i <= i1; i++) {
        let b = (i - x) * ey - (j - y) * ex,
          d = (j - y) * dx - (i - x) * dy,
          k = 1 - b - d;
        if (min(b, d, k) < -1e-6) continue;
        let z = k * A[2] + b * B[2] + d * C[2],
          p = j * w + i;
        if (z <= depth[p]) continue;
        depth[p] = z;
        p *= 4;
        for (let m = 0; m < 3; m++) rgba[p + m] = k * A[m + 3] + b * B[m + 3] + d * C[m + 3];
        rgba[p + 3] = 255;
      }
  }
  // Revolve rings of [radius, height, normal angle, occlusion] about a tilted axis.
  function lathe(X, Y, Z, t, profile, mat = 0, alongZ = false, n = drag ? 56 : 108) {
    let prev,
      T = cos(t),
      S = sin(t);
    for (let [r, l, angle, dark = 1] of profile) {
      let ring = [],
        ca = cos(angle),
        sa = sin(angle);
      for (let i = 0; i <= n; i++) {
        let theta = (i * 2 * PI) / n,
          m = cos(theta),
          q = sin(theta),
          axis = (f, g, h) => (alongZ ? [f, -h, g] : [f * T + g * S, g * T - f * S, h]);
        let [x, y, z] = axis(m * r, l, q * r),
          [nx, ny, nz] = axis(m * ca, sa, q * ca),
          P = project(X + x, Y + y, Z + z);
        let L = c * nx + a * nz,
          M = ny * u - v * (nz * c - nx * a),
          N = ny * v + u * (nz * c - nx * a),
          f = max(0, -0.65 * L + 0.62 * M + 0.44 * N),
          rim = pow(1 - Math.abs(N), 3);
        let spec =
          pow(max(0, -0.51 * L + 0.42 * M + 0.751 * N), 39) * 62 +
          pow(max(0, -0.51 * L + 0.42 * M + 0.751 * N), 195) * 66 +
          pow(max(0, 0.83 * L + 0.28 * M + 0.48 * N), 72) * 48 +
          rim * 20;
        let intensity = 0.62 + 0.53 * f + 0.15 * M + 0.16 * L * L;
        if (mat === 1) {
          let k = 116 + 100 * sin(10 * L + 2 * M) + 34 * M + rim * 62 + spec;
          if (metal === 1) P.push((k * 0.86 + 58) * dark, (k * 0.69 + 28) * dark, (k * 0.36 + 12) * dark);
          else if (metal === 2) P.push(k * 0.21 + 7, k * 0.21 + 7, k * 0.23 + 7);
          else P.push(k * dark, k * dark, k * dark * 0.985);
        } else if (mat === 2) P.push(255, 249 - r * r * 23, 221 - r * r * 61);
        else
          for (let value of mat === 3 ? [32, 29, 26] : paints[paint])
            P.push((value * intensity + spec) * dark);
        ring.push(P);
        if (i && prev) {
          tri(prev[i - 1], ring[i - 1], P);
          tri(P, prev[i], prev[i - 1]);
        }
      }
      prev = ring;
    }
  }
  const up = PI / 2;
  function tube(x, y, z, r, h, mat, t = 0, side = false) {
    lathe(
      x,
      y,
      z,
      t,
      [
        [0, 0, -up],
        [r, 0, 0],
        [r, h - 0.008, 0],
        [r - 0.006, h, up],
        [0, h, up],
      ],
      mat,
      side,
      64,
    );
  }
  tube(0.2, 0.008, 0, 0.8, 0.042, 3);
  lathe(0.2, 0, 0, 0, [
    [0.85, 0.045, -1, 0.4],
    [0.89, 0.058, -0.6, 0.72],
    [0.9, 0.09, 0],
    [0.894, 0.143, 0.21],
    [0.862, 0.185, 0.94],
    [0.803, 0.202, 1.49],
    [0.42, 0.222, up],
    [0, 0.222, up],
  ]);
  tube(0.67, 0.19, 0, 0.114, 0.07, 3);
  tube(0.67, 0.25, 0, 0.101, 0.14, 1);
  tube(0.67, 0.34, 0, 0.057, 2.08, 1);
  tube(-0.2, 0.21, 0.22, 0.095, 0.028, 3);
  tube(-0.2, 0.23, 0.22, 0.074, 0.075, 1);
  tube(-0.32, 2.39, 0, 0.062, 1.02, 1, up);
  tube(0.67, 2.39, -0.15, 0.174, 0.3, 0, 0, true);
  tube(0.67, 2.39, -0.151, 0.09, 0.312, 1, 0, true);
  tube(0.67, 2.39, -0.157, 0.039, 0.324, 3, 0, true);
  let R = [0.96, 0.95, 1.07][shade],
    top = [0.82, 0.81, 0.39][shade],
    profile = [
      [R - 0.016, 0, -1.2],
      [R, 0.014, -0.4],
      [R, 0.042, 0],
    ];
  if (shade === 0)
    for (let i = 1; i <= 22; i++) {
      let b = (i * up) / 22;
      profile.push([R * cos(b), 0.042 + 0.778 * sin(b), Math.atan2(R * sin(b), 0.778 * cos(b))]);
    }
  else if (shade === 1)
    profile.push(
      [R - 0.009, 0.063, 0.62],
      [0.386, 0.77, 0.65],
      [0.358, 0.797, 1.06],
      [0.31, top, up],
      [0, top, up],
    );
  else
    profile.push(
      [R - 0.015, 0.092, 0.56],
      [R - 0.064, 0.126, 1.26],
      [0.4, 0.34, 1.26],
      [0.21, top, up],
      [0, top, up],
    );
  let t = 0.46;
  lathe(-0.49, 2.04, 0, t, profile);
  lathe(
    -0.49,
    2.04,
    0,
    t,
    [
      [0, -0.091, -up],
      [R * 0.7, -0.06, -1.46],
      [R - 0.042, -0.004, -1.31],
      [R - 0.027, 0.018, -0.98],
    ],
    2,
  );
  tube(-0.49 + sin(t) * (top - 0.032), 2.04 + cos(t) * (top - 0.032), 0, 0.127, 0.058, 1, t);
  ctx.putImageData(img, 0, 0);
}
