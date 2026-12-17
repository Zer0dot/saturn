let audio, voices = 0;
function unlock() {
  if (!window.AudioContext) return;
  audio ??= new AudioContext();
  if (audio.state === 'suspended') audio.resume();
}
function play({hz, seconds, pcm, rate}) {
  if (!audio || voices >= 12) return;
  let source;
  if (pcm instanceof Float32Array && pcm.length && pcm.length <= 480000 &&
      Number.isFinite(rate) && rate >= 8000 && rate <= 96000 && pcm.length <= rate * 10) {
    const buffer = audio.createBuffer(1, pcm.length, rate);
    const data = buffer.getChannelData(0);
    for (let i = 0; i < pcm.length; i++) data[i] = Math.max(-1, Math.min(1, pcm[i] || 0));
    source = audio.createBufferSource();
    source.buffer = buffer;
    seconds = buffer.duration;
  } else if (Number.isFinite(hz) && Number.isFinite(seconds)) {
    source = audio.createOscillator();
    source.frequency.value = Math.min(16000, Math.max(20, hz));
    seconds = Math.min(5, Math.max(.02, seconds));
  } else return;
  const volume = audio.createGain();
  const now = audio.currentTime;
  volume.gain.setValueAtTime(0, now);
  volume.gain.linearRampToValueAtTime(.12, now + Math.min(.005, seconds / 2));
  volume.gain.setTargetAtTime(0, now + seconds * .9, seconds * .025);
  source.connect(volume).connect(audio.destination);
  source.onended = () => voices--;
  voices++;
  source.start();
  source.stop(now + seconds);
}

const canvas = document.querySelector('canvas');
function size() {
  const {width, height} = canvas.getBoundingClientRect();
  return {width, height, dpr:Math.min(2, devicePixelRatio, 4096 / Math.max(width, height))};
}
function listen(side, send) {
  new ResizeObserver(() => send({type:'resize', side, ...size()})).observe(canvas);
  let gestures = false, pinch;
  const input = event => send({type:'input', event:{side, ...event}});
  for (const type of ['touchstart','touchmove','touchend','touchcancel']) {
    canvas.addEventListener(type, e => {
      if (!gestures || stopped || e.targetTouches.length !== 2) { pinch = null; return; }
      const [a,b] = e.targetTouches;
      const rect = canvas.getBoundingClientRect();
      const x = (a.clientX+b.clientX)/2 - rect.left, y = (a.clientY+b.clientY)/2 - rect.top;
      const span = Math.max(1, Math.hypot(a.clientX-b.clientX, a.clientY-b.clientY));
      const prev = pinch ?? {x,y,span};
      input({type:'pinch', x,y, scale:span/prev.span, dx:x-prev.x, dy:y-prev.y});
      pinch = {x,y,span};
    }, {passive:true});
  }
  canvas.addEventListener('wheel', e => {
    if (!gestures || stopped || e.metaKey || e.altKey || e.shiftKey || !e.deltaY) return;
    if (side === 'inline' && !e.ctrlKey && document.activeElement !== canvas) return;
    e.stopPropagation();
    e.preventDefault();
    const unit = e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? canvas.clientHeight : 1;
    input({type:'wheel', x:e.offsetX, y:e.offsetY, deltaY:e.deltaY*unit, ctrlKey:e.ctrlKey});
  }, {passive:false});
  // An unclaimed wheel cannot bubble across the sandbox boundary.
  if (!port && (side === 'left' || side === 'right')) {
    document.addEventListener('wheel', e => {
      if (!e.isTrusted || e.defaultPrevented || e.ctrlKey || e.metaKey || e.altKey || e.shiftKey || !e.deltaY) return;
      for (let el = e.target; el; el = el.parentElement) {
        if (el.matches('input,select,textarea') || (el.scrollHeight > el.clientHeight &&
            ['auto','scroll'].includes(getComputedStyle(el).overflowY))) return;
      }
      e.preventDefault();
      tell({type:'wheel', mode:e.deltaMode, delta:e.deltaY});
    }, {passive:false});
  }
  canvas.addEventListener('dblclick', e => {
    if (gestures && !stopped) input({type:'dblclick', x:e.offsetX, y:e.offsetY});
  });
  for (const type of ['pointerdown','pointermove','pointerup','pointercancel']) {
    canvas.addEventListener(type, e => {
      if (type === 'pointerdown') {
        canvas.focus();
        canvas.setPointerCapture(e.pointerId);
      }
      send({type:'input', event:{type, side, x:e.offsetX, y:e.offsetY, id:e.pointerId,
        buttons:e.buttons, button:e.button, pressure:e.pressure}});
    });
  }
  for (const type of ['keydown','keyup']) {
    canvas.addEventListener(type, e => {
      if (gestures && type === 'keydown' && e.key === 'Escape') canvas.blur();
      if (e.ctrlKey || e.metaKey || e.altKey || ['Tab','Escape'].includes(e.key)) return;
      e.preventDefault();
      send({type:'input', event:{type, side, key:e.key, code:e.code, repeat:e.repeat}});
    });
  }
  canvas.onblur = () => { pinch = null; input({type:'blur'}); };
  for (const type of ['pointerdown','pointerup','keydown']) {
    document.addEventListener(type, unlock, {capture:true});
  }
  return message => {
    if (message.type !== 'gestures') return render(message, input);
    gestures = message.enabled === true;
    pinch = null;
  };
}
