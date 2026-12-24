# Live scenes

Scene source is the **body of a JavaScript function** taking one argument, `scene`, run in a dedicated worker. Draw on canvas; use `scene.ui` or `scene.controls` for accessible interaction. No imports, raw HTML, DOM, browser storage, navigation or direct network. Include data directly; never solicit secrets. Examples: [examples/scenes](examples/scenes/README.md).

```js
let n = scene.state?.count ?? 0;
function draw() {
  for (const {ctx, width, height} of scene.views) {
    ctx.clearRect(0, 0, width, height);
    ctx.fillStyle = scene.theme.gold;
    ctx.font = `bold ${Math.max(12, height * .4)}px ${scene.theme.sans}`;
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    ctx.fillText(String(n), width / 2, height / 2, width * .9);
  }
}
scene.controls([
  {type:'button', id:'add', label:'Add one'},
  {type:'button', id:'use', label:'Use count'}
]);
scene.input = e => {
  if (e.type !== 'control') return;
  if (e.id === 'add') {
    scene.save({count:++n});
    scene.tone(440, .08);
    draw();
  } else if (e.id === 'use') scene.propose('Use count', `Count: ${n}`);
};
scene.resize = draw;
draw();
```

## Publishing (`publish_scene`)

| `placement` | For |
|---|---|
| `"inline"` (default) | An answer in context |
| `"left"` | Persistent tools |
| `"right"` | Previews, reference |

- Sides stack and scroll independently; chat keeps its width; narrow screens open a side from its numbered edge tab.
- Assume no minimum canvas size and no other open widget.

| Action | Arguments |
|---|---|
| Create | `{"title":"Gramercy","path":"gramercy.js","placement":"right","height":520,"resources":["osm"]}`. `path` is a private workspace file, or pass `source`. `height` is a pixel hint (180–1200, default 360) |
| Discover | `{"list":true}`: this conversation's ordered inventory with IDs and revisions. Other viewers' local overrides are not shared |
| Stack | `{"title":"Score","path":"echo.js","before":"<map-id>"}` inherits the anchor's side; use `before` or `after`. Inline cards keep their transcript positions |
| Move / revise | `{"scene_id":"<id>","placement":"left"}`; omitted fields are preserved. `status`: `minimized`, `removed`, `active`. Each patch advances the revision; changing code or resources needs fresh approval |

| Viewer control | Effect |
|---|---|
| Header | Minimize, restore, pop out, dock |
| Grip, bottom edge (or menu + arrow keys) | Move, resize |
| Escape | Closes a dialog, then leaves full screen |
| Pin | Holds placement, size and visibility against agent layout changes, not content updates or removal |
| **Follow agent** | Clears local overrides |
| Dismiss | The widget restores from chat |
| Split view | Two coordinated views of one scene |

Hidden surfaces may unload, so save promptly.

## Views, input and sound

- `scene.placement` is the primary view: `inline`, `immersive`, `detached`, `left` or `right`. Paired wings share **one** instance (primary `left`, `scene.views` ordered left, right). Iterate the array; a scene can open in one view.
- Each view has `side`, `width`, `height` (CSS px), `dpr`, `canvas` (OffscreenCanvas) and `ctx` (2D, pre-scaled). Resizing resets the context and calls `scene.resize = view => …`; also draw at startup. For WebGL2, feature-test `new OffscreenCanvas(w,h).getContext('webgl2')`, composite with `ctx.drawImage`, and keep a 2D fallback.
- `scene.frame = (seconds, dt) => …` runs once per animation frame for all views (`dt` in seconds, initially 0, capped at 0.1). Avoid blocking loops; the host stops unresponsive workers.
- `scene.input = event => …` gets `side` and `type`:
  - pointer: `pointerdown`/`pointermove`/`pointerup`/`pointercancel` with `x,y,id,button,buttons,pressure`;
  - keys (when focused): `keydown`/`keyup` with `key,code,repeat`; `blur` to clear held keys. Tab, Escape and system shortcuts stay with the browser;
  - controls: `control` with `id,value`.
- `scene.gestures(true, side = scene.placement)` adds `wheel` (`deltaY` in CSS px, `ctrlKey` for Ctrl+wheel or trackpad pinch), `dblclick` and two-touch `pinch` (incremental `scale`, midpoint `dx,dy`), all with `x,y`. Pointer events continue; clear any single-pointer drag on pinch. Inline wheel needs canvas focus (click or Tab; Escape releases) except Ctrl+wheel. `false` disables. The native desktop keeps Ctrl+wheel for page zoom.
- After interaction, `scene.tone(hz, seconds = .12)` plays a sine tone; `scene.play(samples, rate = 44100)` plays mono audio (−1…1).

## Controls and layout

- `scene.controls(items, side = scene.placement)` replaces the bottom bar (`[]` clears). Each item has `type`, `label` and a unique string `id`. Types: `button`, `label` (display only), `text`, `checkbox`, `range`, `number`, `select`, with `value`, numeric `min,max,step` or string `options`. Values arrive as strings, except checkbox (boolean) and range/number (number or null); buttons send null.
- `scene.ui(tree, side = scene.placement)` replaces the bar with a custom layout (`null` clears); an absolutely positioned root can overlay the canvas:

```js
scene.ui({tag:'section', style:{display:'grid', gap:'12px', padding:'16px',
  background:'var(--surface)'}, children:[
  {tag:'h2', text:'Tempo', style:{margin:'0', color:'var(--cream)'}},
  {tag:'input', type:'range', id:'tempo', label:'Beats per minute',
   min:60, max:180, value:100},
  {tag:'button', id:'play', text:'Play'}
]});
```

- Nodes: `tag`, plain `text`, `children`, `style`, optional `id` (events), `label` (accessible name), `pressed` (toggle buttons), `live:true` (polite announcements), `disabled`; fields also take the bar's value settings plus `placeholder`. Use semantic buttons for clicks. Layout replaces nodes, so don't rebuild every frame or while dragging.
- Tags: sections, headings, paragraphs, spans, lists, tables, `details`/`summary`, `fieldset`, `legend`, `label`, `output`, `meter`, `progress`, `button`, `input`, `textarea`, `select`. No markup strings, arbitrary attributes, scripts, forms or links.
- Styles: camelCase keys, CSS strings with units; flex, grid, positioning, spacing, typography, colors, gradients, borders, shadows, transforms, perspective. No stylesheets, external resources or raw CSS; unsupported properties are ignored.
- `scene.theme` supplies `bg`, `surface`, `cream`, `gold`, `amber`, `sky`, `mute`, `good`, `hot` and fonts `sans`, `mono` (also as `var(--gold)` etc.); default to them unless asked otherwise. `scene.style({bg:'#15212c', gold:'#88eedd'})` updates six-digit hex colors across views and controls.

## State and results

- `scene.state` is restored JSON or null. `scene.save(value)` updates it and requests persistence; save small snapshots at meaningful changes, not every frame. Recreate volatile objects on startup.
- `scene.propose(label, result)` **does not send a message**: it offers a result for human review after an explicit action. Both are visible single-line strings; put the actual answer in `result`. Avoid invisible/control characters and file or attachment markers.

## Public resources

- Declare exact public HTTPS URLs (no secrets, credentials, fragments or custom ports) or the literal `"osm"` in `resources` when publishing.
- Requests need viewer approval, which follows the widget between views for the session; **Disable external data** revokes it.
- Saturn fetches by **zero-based index** for that revision, with no ambient credentials, author headers, request bodies or arbitrary destinations.
- Treat responses as untrusted. Never encode user information in resource choices, coordinates or request timing.
- `await scene.text(index)` → UTF-8 string (`JSON.parse` for JSON).
- `await scene.image(index)` → `ImageBitmap` (PNG, JPEG, WebP); `ctx.drawImage`, then `bitmap.close()`.
- `await scene.tile(index,z,x,y)` → OpenStreetMap raster tile for an `"osm"` entry; integer XYZ, zoom 0–19. Load **only visible tiles**, cache, never prefetch. Saturn adds the © OpenStreetMap contributors credit. Follow the [tile policy](https://operations.osmfoundation.org/policies/tiles/).
- Handle rejection (denied, unavailable, over limit, wrong type) without a retry loop. Ending the scene cancels outstanding reads.

## Limits

| Limit | Value |
|---|---|
| UI nodes per render (incl. options) | 512 |
| UI nesting depth | 24 levels |
| Options per select | 128 |
| Items per control bar | 64 |
| Render message | 128 Ki UTF-16 units |
| Saved state | 32 KiB serialized JSON |
| `propose` label / result | 120 / 2048 UTF-8 bytes |
| Audio | 8–96 kHz, ≤480,000 samples or 10 s (whichever is shorter), ≤12 voices |
| Concurrent resource reads | 4 |
