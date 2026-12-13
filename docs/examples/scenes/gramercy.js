// Publish with resources: ["osm"]. Positions are fractions of the Mercator world.
function point(lat, lon) {
  return {x:(lon + 180) / 360, y:(1 - Math.asinh(Math.tan(lat * Math.PI / 180)) / Math.PI) / 2};
}
const park = point(40.7379, -73.9861);
const cafes = [
  {name:'Irving Farm', address:'71 Irving Pl', ...point(40.73681, -73.98694)},
  {name:'WatchHouse', address:'287 Park Ave S', ...point(40.73952, -73.98664)},
  {name:'Smile To Go', address:'23 Lexington Ave', ...point(40.74003, -73.98421)}
];
const [map, rail] = scene.views;
const {ctx} = map;
const saved = scene.state;
let selected = cafes.find(c => c.name === saved?.cafe) ?? cafes[0];
let center = [saved?.x, saved?.y].every(n => n >= 0 && n <= 1 && Number.isFinite(n)) ? saved : park;
let zoom = Number.isFinite(saved?.zoom) && saved.zoom >= 12 && saved.zoom <= 19 ? saved.zoom : 16;
let drag, repaint, settle, saveTimer, layer = Math.round(zoom);
const cache = new Map(), pending = new Set();
const scale = () => 256 * 2 ** zoom;
const clamp = n => Math.min(1, Math.max(0, n));
function position(c) {
  return [map.width / 2 + (c.x - center.x) * scale(), map.height / 2 + (c.y - center.y) * scale()];
}
function controls() {
  const button = (id,text,label=text) => ({tag:'button', id, text, label});
  const row = children => ({tag:'div', style:{display:'flex', alignItems:'center', gap:'6px', flexWrap:'wrap'}, children});
  const tools = row([button('out','−','Zoom out'),button('in','+','Zoom in'),button('home','Recenter')]);
  const ask = button('ask','Get the vibe');
  const panel = {tag:'section', style:{padding:'8px', display:'grid', gap:'6px', background:'var(--surface)'}, children:[tools]};
  if (rail) {
    panel.style = {...panel.style, position:'absolute', inset:'0', padding:'16px', alignContent:'center', gap:'12px', overflowY:'auto'};
    panel.children.unshift({tag:'strong', text:'Gramercy · Coffee walk'});
    for (const c of cafes) panel.children.push({...button(c.name,c.name+' · '+c.address), pressed:c===selected});
    panel.children.push(ask);
  } else {
    panel.children.push(row([{tag:'select', id:'cafe', label:'Coffee stop', options:cafes.map(c=>c.name), value:selected.name},ask]));
  }
  scene.ui(panel, rail?.side ?? map.side);
}
controls();

async function load(key,z,x,y) {
  pending.add(key);
  try { cache.set(key, await scene.tile(0,z,x,y)); }
  catch { cache.set(key,null); }
  pending.delete(key);
  invalidate();
}
function draw() {
  const {width:w, height:h} = map;
  if (w < 1 || h < 1) return;
  const fetchTiles = !drag && !settle;
  if (fetchTiles) layer = Math.round(zoom);
  const z = Math.min(layer, Math.ceil(zoom));
  const size = scale()/2**z;
  const left = center.x * scale() - w/2, top = center.y * scale() - h/2;
  const missing = [], visible = new Set();
  let unavailable = false;
  ctx.fillStyle = '#252a2c';
  ctx.fillRect(0,0,w,h);
  ctx.font = '12px sans-serif';
  ctx.textAlign = 'center';
  for (let x = Math.max(0,Math.floor(left/size)); x < Math.min(2**z,(left+w)/size); x++) {
    for (let y = Math.max(0,Math.floor(top/size)); y < Math.min(2**z,(top+h)/size); y++) {
      const key = `${z}/${x}/${y}`;
      const a = Math.round(x*size-left), b = Math.round(y*size-top);
      visible.add(key);
      if (cache.get(key)) ctx.drawImage(cache.get(key),a,b,
        Math.round((x+1)*size-left)-a, Math.round((y+1)*size-top)-b);
      else {
        if (cache.has(key)) unavailable = true;
        if (!cache.has(key) && !pending.has(key)) missing.push({key,x,y,d:Math.hypot(a+size/2-w/2,b+size/2-h/2)});
      }
    }
  }
  for (const [key,tile] of cache) {
    if (cache.size <= 80) break;
    if (!visible.has(key)) { tile?.close(); cache.delete(key); }
  }
  if (fetchTiles) for (const t of missing.sort((a,b)=>a.d-b.d)) {
    if (pending.size >= 4) break;
    load(t.key,z,t.x,t.y);
  }
  ctx.lineWidth = 3;
  ctx.strokeStyle = '#fff';
  for (const c of [...cafes.filter(c=>c!==selected),selected]) {
    const [x,y] = position(c);
    ctx.beginPath();
    ctx.arc(x,y,c===selected ? 10 : 7,0,2*Math.PI);
    ctx.fillStyle = c===selected ? '#c34521' : '#145d57';
    ctx.fill(); ctx.stroke();
    if (c===selected) {
      if (x < 0 || x > w || y < 0 || y > h) continue;
      const label = Math.max(60,Math.min(x,w-60));
      ctx.fillStyle = '#191d20';
      ctx.beginPath(); ctx.roundRect(label-54,y-43,108,25,7); ctx.fill();
      ctx.fillStyle = '#fff'; ctx.font = 'bold 13px sans-serif'; ctx.fillText(c.name,label,y-26);
    }
  }
  if (unavailable || missing.length || pending.size) {
    ctx.fillStyle = '#151718e8'; ctx.fillRect(0,0,w,24);
    ctx.fillStyle = scene.theme.cream; ctx.font = '12px sans-serif'; ctx.textAlign = 'center';
    ctx.fillText(unavailable ? 'Map unavailable · Recenter to retry' : 'Loading map…',w/2,16,w-12);
  }
}
function invalidate() {
  repaint ??= setTimeout(() => { repaint = null; draw(); }, 16);
}
function moved() {
  clearTimeout(settle);
  settle = setTimeout(() => { settle = null; invalidate(); }, 120);
  invalidate();
}
scene.resize = moved;
scene.gestures(true, map.side);
moved();
function pan(dx,dy) {
  center = {x:clamp(center.x+dx/scale()), y:clamp(center.y+dy/scale())};
  invalidate();
}
function zoomAt(delta, {x,y,dx=0,dy=0}) {
  x -= map.width/2;
  y -= map.height/2;
  const previous = scale();
  zoom = Math.max(12, Math.min(19, zoom+delta));
  // Keep the old midpoint's world point beneath the moving midpoint.
  const ratio = scale()/previous;
  pan((x-dx)*ratio-x, (y-dy)*ratio-y);
}
let nextSave = 0;
function save(moving = false) {
  const now = performance.now();
  if (moving && now < nextSave) {
    saveTimer ??= setTimeout(() => { saveTimer = null; save(true); }, nextSave-now);
    return;
  }
  clearTimeout(saveTimer);
  saveTimer = null;
  nextSave = moving ? now+50 : 0;
  const state = scene.state;
  if (state?.x === center.x && state.y === center.y && state.zoom === zoom && state.cafe === selected.name) return;
  scene.save({x:center.x,y:center.y,zoom,cafe:selected.name});
}
scene.input = e => {
  if (e.type === 'control' || e.type === 'keydown') {
    const id = e.type === 'control' ? e.id : e.key;
    if (id === 'ask') return scene.propose('Get the vibe',`What's the vibe at ${selected.name}, ${selected.address}, Manhattan?`);
    if (['in','+','='].includes(id)) zoom = Math.min(19, zoom+1);
    else if (['out','-'].includes(id)) zoom = Math.max(12, zoom-1);
    else if (id === 'home' || id === 'Home') {
      center = park; zoom = 16;
      for (const [key,tile] of cache) if (!tile) cache.delete(key);
    } else if (id === 'ArrowUp') pan(0,-64);
    else if (id === 'ArrowDown') pan(0,64);
    else if (id === 'ArrowLeft') pan(-64,0);
    else if (id === 'ArrowRight') pan(64,0);
    else {
      const cafe = cafes.find(c=>c.name===(id==='cafe' ? e.value : id));
      if (!cafe) return;
      center = selected = cafe;
      controls();
    }
  } else if (e.side !== map.side) return;
  else if (e.type === 'wheel') zoomAt(Math.max(-1,Math.min(1,-e.deltaY/(e.ctrlKey ? 70 : 160))), e);
  else if (e.type === 'dblclick') zoomAt(1, e);
  else if (e.type === 'pinch') {
    drag = null;
    if (e.scale === 1 && !e.dx && !e.dy) { moved(); save(); return; }
    zoomAt(Math.log2(e.scale), e);
  } else if (e.type === 'pointerdown' && e.button === 0 && !drag) { drag = {...e, distance:0}; return; }
  else if (drag && e.type === 'pointermove' && e.id === drag.id) {
    pan(drag.x-e.x,drag.y-e.y);
    drag = {...e, distance:drag.distance+Math.hypot(drag.x-e.x,drag.y-e.y)};
    save(true);
    return;
  } else if (!drag && (e.type === 'blur' || e.type === 'pointerup' || e.type === 'pointercancel')) {
    if (saveTimer) save();
    return;
  } else if (drag && (e.type === 'blur' || (e.id === drag.id && ['pointerup','pointercancel'].includes(e.type)))) {
    if (e.type === 'pointerup' && drag.distance < 5) {
      const hit = cafes.find(c=>{const [x,y]=position(c); return Math.hypot(e.x-x,e.y-y)<16;});
      if (hit) {selected=hit; controls();}
    }
    drag = null;
  } else return;
  moved();
  save(e.type === 'wheel' || e.type === 'pinch');
};
