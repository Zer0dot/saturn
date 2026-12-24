# Dioxus 0.7 in Saturn

## API

- 0.7 only: no `cx`, `Scope` or `use_state`.
- Components: `#[component] fn Name(props) -> Element`; props are owned
  (`String`, `Vec<T>`) and `PartialEq + Clone`.
- State: `use_signal`, `use_memo`, `use_resource`, `use_context_provider`,
  `use_context::<Signal<T>>()`. Call a signal to clone, `.read()` to borrow,
  `.write()`/`.with_mut()` to mutate, `.peek()` to read without subscribing.
- Wrap a prop in `ReadSignal` when a memo/resource must react to it.
- RSX: prefer `for` loops to `.map()`; expressions go in braces (`{children}`).
- Assets: `asset!("/assets/x.css")`, paths from the crate root.

## Traps

- **Signal guards:** never hold one across `.await` (`clippy.toml` denies it).
  Drop a guard before re-borrowing the same signal or it panics.
- **Reactivity:** `.read()` inside `use_effect`/`use_memo` subscribes. An
  effect that reads then writes the same signal loops; guard the write.
- **`.retain()`** on a signal's `Vec` notifies even when nothing is removed;
  check `.any()` first.
- **Component reuse (dioxus#3864):** prop changes reuse the instance and `key`
  on a singleton is a no-op. Track a `current_agent` signal, reset state on
  change, and make `use_resource` read that signal, not a captured `String`.
- **Block-wrapped RSX** (`{ let x = …; rsx! { … } }` inside `rsx!`) silently
  loses reactivity; read signals before `rsx!` or extract a component.
- **Function-wrapped rows** (`for x in xs { {render(x)} }`) put `key` one level
  too deep, so rows reconcile by position; use a `#[component]` with `key:`.
- **SSE buffer bridge:** SSE handlers push into per-agent buffers in context
  state (`HistoryStreamState.buffers`); views drain them in `use_effect`.
- **SSE detail events** (chunks, history rows) arrive only for agents in
  `WarmChats`; a view on another agent needs REST, or a new source there.
- **Listeners:** use `Listener::new` or `add_listener` from the lib's `dom`
  module; dropping the returned `Listener` removes it.
- **Browser access:** prefer the lib's `dom` helpers (`by_id`, `stored`, …);
  their window lookups return `None` off the browser, so native tests can run.
- **Popovers:** prefer native `popover="auto"`. Light-dismiss is unreliable on
  SVG click targets, so canvas `onmousedown` closes panels explicitly; mirror
  the popover `toggle` event back into the signal. No Tailwind display class
  on the popover root (it overrides `[popover] { display: none }`).
- **Browser callbacks** (rAF, timers) on `use_signal` handles use
  `try_read`/`try_write`: the component can unmount first.
- **Unmount mid-await:** when the awaited work can unmount its own component
  (e.g. via its SSE echo), run it with `dioxus::core::spawn_forever`.
- **UTF-8:** truncate with `helpers/format.rs::truncate_text`; never byte-slice.
