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
      if (e.ctrlKey || e.metaKey || e.altKey || ['Tab','Escape'].includes(e.key)) return;
      e.preventDefault();
      send({type:'input', event:{type, side, key:e.key, code:e.code, repeat:e.repeat}});
    });
  }
  canvas.onblur = () => send({type:'input', event:{type:'blur', side}});
  for (const type of ['pointerdown','pointerup','keydown']) {
    document.addEventListener(type, unlock, {capture:true});
  }
  return message => render(message, event => send({type:'input', event:{...event, side}}));
}
