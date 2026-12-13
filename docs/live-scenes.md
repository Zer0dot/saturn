# Live scenes

Write the scene source as the **body of a JavaScript function** with one argument, `scene`. It runs in a dedicated worker. Use canvas for animation and `scene.ui` or `scene.controls` for accessible interactions. No imports, raw HTML, DOM, browser storage, navigation, or direct network. Include data directly; never solicit secrets.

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

## The conversation workspace

Publish independent widgets with `publish_scene`. Use `placement:"inline"` (the default) for an answer in context, `"left"` for persistent tools and `"right"` for previews or reference material. Both sides stack and scroll independently. Chat keeps its configured width. On narrow screens open a side from its numbered edge tab. Do not assume any minimum canvas dimensions or that another widget is open.

- Create: `{"title":"Gramercy","path":"gramercy.js","placement":"right","height":520,"resources":["osm"]}`. Use a private workspace file or pass `source` directly. Height is a hint in pixels (180–1200, default 360).
- Discover: `{"list":true}` returns this conversation’s ordered inventory, including IDs and revision numbers. Other viewers’ local overrides are not shared.
- Stack: `{"title":"Score","path":"echo.js","before":"<map-id>"}` inherits the anchor’s side. Use either `before` or `after`. Inline cards stay at their original transcript positions.
- Move or revise: `{"scene_id":"<score-id>","placement":"left"}`. Omitted fields are preserved. Use `status` of `minimized`, `removed` or `active` to fold, remove or restore the widget. Each patch advances its revision. Changing code or the resource list requires fresh approval.

Use the widget header to minimize, restore, pop out or dock. Escape closes a dialog first, then returns from full screen. Drag a grip to move a widget, drag its bottom edge to resize, or use the menu and arrow keys on the resize handle. Pinning holds placement, size and visibility against agent layout changes, not content updates or removal. Dismissed widgets can be restored from chat. Choose **Follow agent** to clear local overrides. Hidden surfaces may be unloaded; save changes promptly. Split view shows two coordinated views of one scene, not two separate widgets.

## Views, input and sound

- `scene.placement` identifies the primary view: `inline`, `immersive`, `detached`, `left` or `right`. Paired wings share **one** instance with primary `left` and `scene.views` ordered left, right. Iterate the array; a scene can open in just one view.
- Each view has `side`, `width`, `height` (CSS pixels), `dpr`, `canvas` (OffscreenCanvas), and `ctx` (2D, already scaled). Resizing resets the drawing context and calls `scene.resize = view => …`. Draw once at startup too. For GPU 3D, feature-test `new OffscreenCanvas(w,h).getContext('webgl2')` and composite the separate canvas with `ctx.drawImage`; provide a 2D fallback.
- `scene.frame = (seconds, dt) => …` runs once for all views per animation frame. `dt` is in seconds, initially zero, capped at 0.1. Avoid blocking loops. The host stops unresponsive workers.
- `scene.input = event => …` receives `side` and `type`. Canvas events: `pointerdown`, `pointermove`, `pointerup`, `pointercancel` with `x,y,id,button,buttons,pressure`; focused `keydown`, `keyup` with `key,code,repeat`; `blur` to clear held keys. Tab, Escape and system shortcuts stay with the browser. Controls send `control` with `id,value`.
- `scene.gestures(true, side = scene.placement)` opts a canvas into `wheel` (`deltaY` in CSS px, `ctrlKey` for Ctrl+wheel or trackpad pinch), `dblclick`, and two-touch `pinch` (incremental `scale`, midpoint movement `dx,dy`). All include `x,y` at the cursor or current midpoint. Pointer events continue; clear any single-pointer drag on pinch. Inline wheel requires canvas focus (click or Tab; Escape releases), except Ctrl+wheel. Pass `false` to disable. Panel scrolling is unaffected. The native desktop reserves Ctrl+wheel for page zoom before events reach the scene.
- After interaction, `scene.tone(hz, seconds = .12)` plays a sine tone. `scene.play(samples, rate = 44100)` plays mono audio (numbers from −1 to 1, 8–96 kHz, up to 480,000 samples or 10 seconds, whichever is shorter). Up to 12 concurrent voices.

## Layout

`scene.controls(items, side = scene.placement)` replaces the bottom bar. Each item has `type`, `label` and a unique string `id`. Types include `button`, `label` (display only), `text`, `checkbox`, `range`, `number`, `select`. Provide `value`, numeric `min,max,step`, or `options` (strings) as appropriate. Input values are strings except checkboxes (boolean) and ranges/numbers (number or null); button clicks send null. Use `[]` to clear.

`scene.ui(tree, side = scene.placement)` replaces the bar with a custom layout. Use `null` to clear. An absolutely positioned root can overlay the canvas. Example:

```js
scene.ui({tag:'section', style:{display:'grid', gap:'12px', padding:'16px',
  background:'var(--surface)'}, children:[
  {tag:'h2', text:'Tempo', style:{margin:'0', color:'var(--cream)'}},
  {tag:'input', type:'range', id:'tempo', label:'Beats per minute',
   min:60, max:180, value:100},
  {tag:'button', id:'play', text:'Play'}
]});
```

Nodes take `tag`, plain `text`, `children`, `style`, optional `id` for events, `label` for an accessible name, `pressed` (boolean) for toggle buttons, `live:true` for polite announcements and `disabled`. Use semantic buttons for clicks. Fields accept the same value settings as the bar plus `placeholder`. Layout replaces nodes; avoid rebuilding on each frame or while dragging. Keep below 512 nodes including options, 24 levels, 128 options per select, 64 items per bar and 128 Ki UTF-16 units per render message.

- Tags include sections, headings, paragraphs, spans, lists, tables, `details`/`summary`, `fieldset`, `legend`, `label`, `output`, `meter`, `progress`, `button`, `input`, `textarea`, `select`. No markup strings, arbitrary attributes, scripts, forms or links.
- Styles use camelCase and CSS strings with units. Supported families include flex, grid, positioning, spacing, typography, colors, gradients, borders, shadows, transforms and perspective. No stylesheets, external resources or raw CSS. Unsupported properties are ignored.
- `scene.theme` supplies Saturn's `bg`, `surface`, `cream`, `gold`, `amber`, `sky`, `mute`, `good`, `hot` and font families `sans`, `mono`. Styles can use `var(--gold)` etc. Default to these unless asked for a different look. `scene.style({bg:'#15212c', gold:'#88eedd'})` updates six-digit hex colors across views and controls.

## State and results

`scene.state` contains restored JSON or null. `scene.save(value)` updates it and requests persistence. Save small snapshots at meaningful changes, not every frame; limit serialized JSON to 32 KiB. Recreate volatile objects on startup.

`scene.propose(label, result)` **does not send a message**. It offers a result for human review. Use after an explicit action. Both arguments must be visible, single-line strings (label ≤120 UTF-8 bytes, result ≤2048). Avoid invisible or control characters, file and attachment markers. Put the actual answer in `result`, not only in `label`.

## Public resources

Declare exact public HTTPS URLs (no secrets, credentials, fragments or custom ports) or the literal `"osm"` in the `resources` array when publishing. Requests require viewer approval. Approval follows a widget between views for the current session. Use **Disable external data** to revoke it. Saturn fetches by **zero-based index** for that scene revision; no ambient browser credentials, author-supplied headers, request bodies or arbitrary destinations. Treat responses as untrusted data. Never encode user information in resource choices, coordinates or request timing.

- `await scene.text(index)` → UTF-8 string; use `JSON.parse` for JSON.
- `await scene.image(index)` → `ImageBitmap` for PNG, JPEG or WebP. Use `ctx.drawImage` and `bitmap.close()` when done.
- `await scene.tile(index,z,x,y)` → OpenStreetMap raster tile (`ImageBitmap`) for an `"osm"` entry. Use integer XYZ coordinates, zoom 0–19. Load **only visible tiles**; cache and never prefetch. Saturn supplies the linked © OpenStreetMap contributors credit below the map. Follow the [tile policy](https://operations.osmfoundation.org/policies/tiles/).

Allow at most four concurrent reads. Handle rejection (denied, unavailable, over limit or wrong type) without a retry loop. End the scene to cancel outstanding reads.

[Gramercy](examples/scenes/gramercy.js) uses `{"title":"Gramercy","path":"gramercy.js","resources":["osm"]}`. Drag or use arrow keys to pan; zoom with the wheel (click first when inline), pinch, double-click, buttons or `+`/`-`. Choose a coffee stop to preview a question with **Get the vibe**.
