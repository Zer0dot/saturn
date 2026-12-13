const tell = message => parent.postMessage(JSON.stringify(message), '*');
let worker, port, stopped = false;
function stop(message) {
  if (stopped) return;
  stopped = true;
  worker?.terminate();
  audio?.close();
  port?.postMessage({type:'stop'});
  port?.close();
  if (message) {
    const line = text(message, 120).replace(/[\p{C}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]/gu, ' ').trim();
    tell({type:'error', message:line || 'Scene failed'});
  }
}
window.onpagehide = () => stop();
window.onerror = message => stop(message);
window.addEventListener('keydown', event => {
  if (event.key === 'Escape' && !event.repeat && !event.isComposing && event.isTrusted)
    tell({type:'escape'});
});

function start({source, placement, state, preview}, views) {
  // Source must never be parsed in the frame, even for syntax checking.
  const url = URL.createObjectURL(new Blob([
    '"use strict"; delete self.Worker; delete self.SharedWorker; (',
    boot.toString(), ')(function(scene){\n', source, '\n});'
  ], {type:'text/javascript'}));
  try { worker = new Worker(url); }
  finally { URL.revokeObjectURL(url); }
  worker.onerror = e => stop(e.message || 'Scene failed to load');
  const draw = listen(placement, data => {
    worker.postMessage(data);
    if (data.event?.type !== 'pointermove') changed();
  });
  const epoch = performance.now();
  let pending = false, deadline, heartbeat, count = 0, period = epoch, lastProposal = -Infinity;
  let reads = 0, budget = 120, updated = epoch;
  // Coalesce state changes and tile bursts. Never copy on the frame loop.
  let capture, painted = false;
  function changed(delay = 180) {
    if (!preview || !painted) return;
    clearTimeout(capture);
    capture = setTimeout(() => {
      if (stopped || reads || !canvas.width || !canvas.height) return;
      try {
        const scale = Math.min(1, 1024 / Math.max(canvas.width, canvas.height));
        const copy = new OffscreenCanvas(Math.ceil(canvas.width * scale), Math.ceil(canvas.height * scale));
        copy.getContext('2d').drawImage(canvas, 0, 0, copy.width, copy.height);
        const image = copy.transferToImageBitmap();
        parent.postMessage(image, '*', [image]);
      } catch { preview = false; } // Snapshotting is optional on older WebKit.
    }, delay);
  }
  function read({id, kind, index, z, x, y}) {
    if (!Number.isSafeInteger(id)) return;
    const request = JSON.stringify({kind, index, z, x, y});
    const now = performance.now();
    budget = Math.min(120, budget + (now - updated) / 500);
    updated = now;
    if (request.length > 160 || reads >= 4 || budget < 1) {
      worker.postMessage({type:'resource', id});
      return;
    }
    const {port1, port2} = new MessageChannel();
    reads++;
    budget--;
    port1.onmessage = async ({data}) => {
      port1.close();
      if (stopped) return;
      try {
        if (!data) throw Error('Resource unavailable');
        const [type, bytes] = data;
        // WebKit cannot reliably read Blob-backed images in opaque workers.
        const payload = type === 'text/plain' ? new TextDecoder().decode(bytes) :
          await createImageBitmap(new Blob([bytes], {type}));
        if (stopped) return payload.close?.();
        worker.postMessage({type:'resource', id, payload}, typeof payload === 'string' ? [] : [payload]);
      } catch {
        if (!stopped) worker.postMessage({type:'resource', id});
      } finally {
        if (--reads === 0) changed(60);
      }
    };
    parent.postMessage(request, '*', [port2]);
  }
  function tick(timeout = 5000) {
    if (stopped) return;
    pending = true;
    deadline = setTimeout(() => stop('Scene stopped responding'), timeout);
    worker.postMessage({type:'tick', time:(performance.now() - epoch) / 1000});
  }
  worker.onmessage = ({data}) => {
    if (stopped) return;
    const now = performance.now();
    if (now - period > 1000) { count = 0; period = now; }
    if (++count > 600) return stop('Too many scene messages');
    if (data?.pcm instanceof Float32Array) {
      if (Number.isFinite(data.rate) && data.pcm.length <= 480000) sound({pcm:data.pcm, rate:data.rate});
      return;
    }
    if (typeof data !== 'string' || data.length > 131072) return stop('Invalid scene message');
    const msg = JSON.parse(data);
    switch (msg?.type) {
      case 'resource': read(msg); break;
      case 'done':
        if (pending) {
          pending = false;
          if (!painted) { painted = true; changed(); }
          clearTimeout(deadline);
          // Keep checking static workers for hung input/timers within the
          // same five-second budget without waking on every display frame.
          if (msg.idle === true) {
            heartbeat = setTimeout(() => {
              heartbeat = undefined;
              tick(4000);
            }, 1000);
          } else requestAnimationFrame(() => tick());
        }
        break;
      case 'wake':
        if (heartbeat !== undefined) {
          clearTimeout(heartbeat);
          heartbeat = undefined;
          requestAnimationFrame(() => tick());
        }
        break;
      case 'error': stop(text(msg.message) || 'Scene error'); break;
      case 'state':
        changed();
        if (msg.state !== undefined && bytes(msg.state) <= 32768) tell({type:'state', state:msg.state});
        else stop('Invalid scene state');
        break;
      case 'proposal':
        if (now - lastProposal < 250) break;
        lastProposal = now;
        if (validLine(msg.label, 120) && validLine(msg.result, 2048)) {
          tell({type:'proposal', label:msg.label, result:msg.result});
        } else stop('Invalid scene proposal');
        break;
      case 'tone':
        if (Number.isFinite(msg.hz) && Number.isFinite(msg.seconds)) sound({hz:msg.hz, seconds:msg.seconds});
        break;
      case 'gestures': case 'ui': case 'controls': case 'style':
        if (msg.type === 'style' || msg.side === placement) draw(msg);
        if (msg.type === 'style' || msg.side === 'right') port?.postMessage(msg);
        break;
    }
  };
  function validLine(line, max) {
    return typeof line === 'string' && new TextEncoder().encode(line).length <= max &&
      /[\p{L}\p{N}\p{P}\p{S}]/u.test(line) &&
      !/[\p{C}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}]|\[(file|attachment):/iu.test(line);
  }
  function bytes(value) { return new TextEncoder().encode(JSON.stringify(value)).length; }
  function sound(options) {
    if (audio) play(options);
    else port?.postMessage({type:'sound', ...options});
  }
  worker.postMessage({type:'start', views, placement, state, theme}, views.map(v => v.canvas));
  tick();
}

window.onmessage = event => {
  if (event.source !== parent || typeof event.data !== 'string' || stopped) return;
  const init = JSON.parse(event.data);
  if (init?.type !== 'init') return;
  window.onmessage = null;
  port = event.ports[0];
  if (!canvas.transferControlToOffscreen) return stop('OffscreenCanvas is unavailable');
  const view = {side:init.placement, ...size(), canvas:canvas.transferControlToOffscreen()};
  if (!port) return start(init, [view]);
  // A paired scene shares one worker, never the trusted port itself.
  if (view.side === 'right') {
    const draw = listen('right', data => port.postMessage(data));
    port.onmessage = ({data}) => {
      if (data.type === 'stop') stop();
      else if (data.type === 'sound') play(data);
      else draw(data);
    };
    port.postMessage({type:'join', view}, [view.canvas]);
  } else {
    port.onmessage = ({data}) => {
      if (data.type === 'stop') stop();
      else if (data.type === 'join') start(init, [view, data.view]);
      else worker.postMessage(data);
    };
  }
};
tell({type:'ready'});
