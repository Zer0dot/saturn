# UI foundation and isolated playground

The `saturn-app-client::ui` library exposes controlled presentation components.
The production App does not yet mount them. `ui-gallery` is default-off and
selects a local-fixture root **before** App bootstrap at `?ui-gallery=1` or with
an explicit `data-ui-gallery="1"` marker on the HTML root.
It does not mount production Settings, authenticate, open SSE, or save settings.

## Run

From `crates/saturn-app-client`:

```sh
dx serve --platform web --features ui-gallery --port 8117
# Open http://localhost:8117/?ui-gallery=1
```

For a static preview, build from that directory:

```sh
dx build --platform web --features ui-gallery --debug-symbols false
```

Then from the repository root:

```sh
python3 scripts/serve-ui-gallery.py --port 8117 \
  --directory target/dx/saturn-app-client/debug/web/public
```

The static server marks its entry HTML as fixture-only without a redirect and
provides no runtime proxy. Normal builds do not contain the gallery. Do not use the
feature-enabled build as a production artifact; opening an ordinary URL under
`dx serve` still selects the existing App.

## Visual rules

- Near-black surfaces, warm text, restrained amber actions; red stays destructive.
- Compact controls and quiet borders; elevation is reserved for overlays.
- Intentional variants remain distinct: serif scene copy vs sans UI, identity
  circles vs tiles, neutral human bubbles vs unboxed assistant content.
- No filler or routine explanatory blurbs around controls. Use intuitive labels,
  grouping and visible state; retain necessary scope, risk and error information.
- Clickable Settings names are brighter than noninteractive category headings.
- Outside-click dismissal is the shared-modal default, using the same close
  request as Escape and the close button; do not bypass unapplied-draft guards.
- Never infer execution state, permissions, successful saves, or connectivity.
- Preserve drafts and reading context; failed/conflicting saves cannot claim success.
- Keyboard interaction and accessible names are component contracts, not polish.

`assets/ui.css` is the sole declaration of the new `--ui-*` semantic tokens.
All selectors are scoped to `.saturn-ui`; `UiTheme` loads that asset. Background,
panel, surface, raised, text, muted text, action, danger and keyboard-focus roles
are deliberately separate. The muted text role is brighter than the old small
secondary text for contrast. Spacing, control/panel radius and short transitions
also use tokens. Reduced motion removes those transitions through the OS media
query. The pilot retains the app's authored/compiled Tailwind stylesheets; it
neither hand-edits generated Tailwind output nor globally rethemes legacy UI.
Legacy `main.css`/Tailwind token duplication is not migrated in this slice.

## Components

| Component | Controlled input | Intent / local behavior |
| --- | --- | --- |
| `UiTheme` | Children | Scoped token/style boundary |
| `ActionButton` | Label, tone, disabled, busy | Click; native button, busy disables |
| `ToggleField` | ID, label, checked, disabled | Boolean change; associated native label |
| `Feedback` | Idle/saving/saved/error | Polite live feedback; no derived status |
| `DialogFrame` | Unique ID, title, optional layout class, children | Close request; native modal focus containment, Escape, return to opener |
| `StagedTextEditor` | ID, label, description, draft, dirty, save state, read-only | Input/Apply/Reset; no persistence or hidden commits |

A primary-pointer click on the backdrop requests close, as do Escape and the
close button. The gesture must start and end outside: selecting/dragging from
inside to outside, right-clicking, or clicking empty space inside does not close.
The owner decides whether the request closes immediately or displays the existing
unapplied-draft guard. No draft is silently discarded. Native dialog support is
required. The owner mounts/unmounts the frame; surviving openers receive focus on
unmount. A frame's ID and field IDs must be unique. The fixture close guard is
only relevant while its current draft is dirty: Reset, returning to the saved
text, or successful Apply clears the warning and consumes that close request.
Failure/conflict keep the dirty draft guarded; discard stays disabled during save.

Settings uses the `ui-settings-dialog` variant: a taller, more square frame with
small viewport margins (up to 960 × 900 CSS pixels). Its navigation/content grid
fills the remaining height rather than imposing a fixed 420px content cap.
Only real content overflow scrolls, independently inside navigation or content;
the dialog header stays available. Narrow and short windows still fit the viewport,
and long content or zoom can legitimately require scrolling. This sizing is
Settings-specific, not a rule that every modal should fill the window.

```rust,ignore
use saturn_app_client::ui::{EditorState, StagedTextEditor};

rsx! {
    StagedTextEditor {
        id: "canvas-guidance",
        label: "Canvas instructions",
        description: "Adds shared guidance to Saturn’s base instructions.",
        value: draft,
        dirty,
        state: EditorState::Ready,
        readonly: !can_edit,
        on_input: update_draft,
        on_apply: request_commit,
        on_reset: restore_baseline,
    }
}
```

Controllers own saved baselines/revisions, drafts, persistence, identity,
permissions and network effects. `readonly` is presentation, not authorization.
Apply is disabled on no-op, busy, read-only or conflict; Reset uses an owner's
callback. Saving locks this editor's input. Do not attach an agent wake, runtime
mutation or secret to a primitive. Existing history/cache/stream/auth controllers
remain unchanged.

## Fixture behavior

The Settings pilot includes General and Instructions only, not the complete
category/search/inventory design. General preference saves are simulated.
Desktop alerts never request real browser permission. Instructions demonstrate
staging, no-op, empty clear, successful/failed/conflicting saves, reset, read-only,
loading/unavailable, category draft preservation and guarded closing. The base
reference is conspicuously fixture text, not an invented effective prompt.

Choose an outcome/role/load state outside the dialog, then open Settings. Apply
settles after 650ms locally. Failure keeps the draft; conflict keeps the draft
and changes the fixture baseline. Reset in that fixture accepts the new baseline.
No browser or server persistence is implemented here.

## Verify

```sh
cargo fmt --check
cargo test -p saturn-app-client --features ui-gallery
cargo clippy -p saturn-app-client --all-targets --features ui-gallery -- -D warnings
cargo clippy -p saturn-app-client --target wasm32-unknown-unknown --features ui-gallery -- -D warnings
cargo test -p saturn-app-client --no-default-features --features 'web ui-gallery'
```

Rust tests cover controlled markup/labels/disabled and live-feedback semantics
and the fixture editor's transitions. Browser verification is still necessary
for modal focus/Tab/Escape/return, narrow scroll, zoom and actual layout. During
all gallery interactions, trace requests and assert no runtime `/api/`, event
stream or collaboration WebSocket traffic. Normal feature-off App verification
is distinct. A working preview is not an independent audit or a shipped feature.

The browser smoke script uses Playwright Core as test tooling only:

```sh
npm install --prefix .local/ui-browser --no-save playwright-core@1.63.0
NODE_PATH="$PWD/.local/ui-browser/node_modules" \
  CHROMIUM_PATH=/path/to/chromium UI_GALLERY_URL=http://127.0.0.1:8117/ \
  node scripts/ui-gallery-smoke.cjs
python3 -m unittest discover -s scripts -p test_ui_gallery_server.py
```

`UI_SCREENSHOTS` optionally saves browser captures. The smoke test excludes only
the Dioxus dev-server socket; release previews do not open that socket. It asserts
no runtime API/event stream or collaboration socket traffic.
