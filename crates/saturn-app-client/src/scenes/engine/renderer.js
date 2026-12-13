const theme = {
  bg:'#0a0b0c', surface:'#151617', gold:'#d6a14e', cream:'#eee9e0',
  mute:'#a39d94', amber:'#bc8a3f', sky:'#9bbfe8', good:'#5ec27a', hot:'#eda29b',
  sans:'-apple-system, BlinkMacSystemFont, "SF Pro Text", Inter, sans-serif', mono:'ui-monospace, SFMono-Regular, monospace'
};
const root = document.documentElement;
for (const [key, value] of Object.entries(theme)) root.style.setProperty('--' + key, value);

const words = list => new Set(list.trim().split(/\s+/));
const tags = words(`div span p section article header footer main nav aside figure figcaption
  h1 h2 h3 h4 h5 h6 strong b em i small code pre blockquote br hr ul ol li dl dt dd
  table thead tbody tfoot tr th td caption details summary time mark sub sup kbd
  fieldset legend label output progress meter button input textarea select`);
const styles = words(`display position top bottom left right inset zIndex overflow overflowX overflowY
  width height minWidth minHeight maxWidth maxHeight aspectRatio margin marginTop marginBottom
  marginLeft marginRight padding paddingTop paddingBottom paddingLeft paddingRight gap rowGap
  columnGap flex flexWrap flexDirection flexGrow flexShrink flexBasis alignItems alignSelf
  alignContent justifyContent justifyItems justifySelf placeItems gridTemplateColumns
  gridTemplateRows gridRow gridColumn gridAutoFlow order color background backgroundColor
  backgroundSize backgroundPosition border borderTop borderBottom borderLeft borderRight
  borderRadius borderColor borderStyle borderWidth borderCollapse boxShadow opacity accentColor
  font fontFamily fontSize fontWeight fontStyle lineHeight letterSpacing textAlign textDecoration
  textShadow textTransform textOverflow whiteSpace overflowWrap verticalAlign listStyleType
  transform transformOrigin perspective transformStyle backfaceVisibility cursor pointerEvents userSelect`);
const functions = words(`var min max clamp calc repeat minmax fit-content rgb rgba hsl hsla oklch
  linear-gradient radial-gradient conic-gradient repeating-linear-gradient repeating-radial-gradient
  translate translateX translateY translateZ translate3d rotate rotateX rotateY rotateZ rotate3d
  scale scaleX scaleY scaleZ scale3d skew skewX skewY perspective matrix matrix3d`);
const text = (value, limit = 256) => typeof value === 'string' || typeof value === 'number'
  ? String(value).slice(0, limit) : '';

function decorate(element, style) {
  for (const [name, raw] of Object.entries(style ?? {})) {
    if (!styles.has(name)) continue;
    const value = text(raw, 512);
    if (!/^[\w\s.,():#%+*/'"-]+$/.test(value) || value.includes('/*')) continue;
    if ([...value.matchAll(/([\w-]+)\s*\(/g)].every(m => functions.has(m[1]))) {
      element.style[name] = value;
    }
  }
}

function render(message, input) {
  if (message.type === 'style') {
    for (const key of Object.keys(theme)) {
      const color = message.colors?.[key];
      if (typeof color === 'string' && /^#[\da-f]{6}$/i.test(color) && !['sans','mono'].includes(key)) {
        root.style.setProperty('--' + key, color);
      }
    }
    return;
  }
  const panel = document.querySelector('#panel');
  const focused = document.activeElement;
  let restore, count = 0;
  function node(spec, depth = 0) {
    if (++count > 512 || depth > 24) throw Error('Scene layout too large');
    if (!tags.has(spec?.tag)) throw Error('Unsupported scene element');
    const {tag, type, id, value, label} = spec;
    const el = document.createElement(tag);
    decorate(el, spec.style);
    el.textContent = text(spec.text, 8192);
    if (label) el.setAttribute('aria-label', text(label));
    if (tag === 'button' && typeof spec.pressed === 'boolean') el.setAttribute('aria-pressed', spec.pressed);
    if (spec.live === true) el.setAttribute('aria-live', 'polite');
    if (spec.disabled === true) el.disabled = true;
    if (tag === 'input' || tag === 'textarea') {
      el.autocomplete = 'off';
      el.maxLength = 4096;
      el.spellcheck = false;
      el.placeholder = text(spec.placeholder);
      if (tag === 'input') {
        el.type = ['number','range','checkbox','color','date','time'].includes(type) ? type : 'text';
        el.checked = value === true;
        el.step = text(spec.step);
      }
    }
    if (tag === 'select' && Array.isArray(spec.options)) {
      for (const option of spec.options.slice(0, 128)) {
        if (++count > 512) throw Error('Too many options');
        el.add(new Option(text(option), text(option)));
      }
    }
    if (['input','progress','meter'].includes(tag)) {
      if (Number.isFinite(spec.min)) el.min = spec.min;
      if (Number.isFinite(spec.max)) el.max = spec.max;
    }
    if (['progress','meter'].includes(tag) && Number.isFinite(value)) el.value = value;
    const field = ['input','textarea','select'].includes(tag);
    if (field && value != null) el.value = text(value, 4096);
    if (typeof id === 'string' && id.length <= 128) {
      el.dataset.control = id;
      if (focused?.dataset.control === id && focused.tagName === el.tagName) restore = el;
      el.addEventListener(field ? 'input' : 'click', event => {
        event.stopPropagation();
        const value = el.type === 'checkbox' ? el.checked : ['range','number'].includes(el.type)
          ? el.valueAsNumber : field ? el.value.slice(0, 4096) : null;
        input({type:'control', id, value});
      });
    }
    if (!field && Array.isArray(spec.children)) {
      for (const child of spec.children) el.append(node(child, depth + 1));
    }
    return el;
  }
  const bar = message.type === 'controls';
  const fragment = document.createDocumentFragment();
  if (bar) {
    for (const item of message.items.slice(0, 64)) {
      const {label, type} = item;
      if (type === 'label') fragment.append(node({tag:'span', text:label}));
      else if (type === 'button') fragment.append(node({...item, tag:'button', text:label}));
      else fragment.append(node({tag:'label', text:label, children:[
        {...item, tag:type === 'select' ? 'select' : 'input'}
      ]}));
    }
  } else if (message.tree) fragment.append(node(message.tree));
  panel.classList.toggle('bar', bar);
  panel.replaceChildren(fragment);
  if (restore) {
    restore.focus({preventScroll:true});
    if (restore.selectionStart != null && focused.selectionStart != null) {
      restore.setSelectionRange(focused.selectionStart, focused.selectionEnd);
    }
  }
}
