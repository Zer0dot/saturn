// Serialized into a dedicated worker. This entire realm is untrusted.
function boot(run) {
  const emit = data => postMessage(JSON.stringify(data));
  const resize = (view, {width, height, dpr}) => {
    Object.assign(view, {width, height, dpr});
    view.canvas.width = Math.max(1, Math.round(width * dpr));
    view.canvas.height = Math.max(1, Math.round(height * dpr));
    view.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  };
  let scene, previous = 0;
  self.onmessage = ({data}) => {
    if (data.type === 'start') {
      const {views, placement, state, theme} = data;
      for (const view of views) {
        view.ctx = view.canvas.getContext('2d');
        if (!view.ctx) throw Error('Canvas 2D is unavailable');
        resize(view, view);
      }
      scene = {
        views, placement, state, theme,
        save(state) { scene.state = state; emit({type:'state', state}); },
        propose(label, result) { emit({type:'proposal', label, result}); },
        controls(items, side = placement) { emit({type:'controls', items, side}); },
        ui(tree, side = placement) { emit({type:'ui', tree, side}); },
        style(colors) {
          Object.assign(theme, colors);
          emit({type:'style', colors});
        },
        tone(hz, seconds = .12) { emit({type:'tone', hz, seconds}); },
        play(samples, rate = 44100) {
          const pcm = Float32Array.from(samples);
          postMessage({pcm, rate}, [pcm.buffer]);
        }
      };
      run(scene);
    } else if (data.type === 'tick') {
      scene.frame?.(data.time, previous ? Math.min(.1, data.time - previous) : 0);
      previous = data.time;
      emit({type:'done'});
    } else if (data.type === 'resize') {
      const view = scene.views.find(v => v.side === data.side);
      if (view.width !== data.width || view.height !== data.height || view.dpr !== data.dpr) {
        resize(view, data);
        scene.resize?.(view);
      }
    } else if (data.type === 'input') {
      scene.input?.(data.event);
    }
  };
  self.onunhandledrejection = e => emit({type:'error', message:String(e.reason)});
}
