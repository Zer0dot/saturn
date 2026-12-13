# Scene examples

Each file is a complete `publish_scene` source. Copy one into the agent’s private workspace, then call the tool with e.g. `{"title":"Coffee walk","path":"roam.js"}`. Add the returned `scene_id` to publish a revision of the same scene.

- [Gramercy](gramercy.js) — Publish with `"resources":["osm"]` and approve tile access to pan and zoom around Manhattan. Café pins are illustrative, not a live directory.
- [Roam](roam.js) — Pick a café to trace a fictional walking route. **Get the vibe** previews a question about the selected stop. Saved state: `cafe` (name).
- [Forma](forma.js) — Choose a shade, lacquer and hardware. Drag the lamp or focus the canvas and use arrow keys. **Original** compares with the starting design. **Keep design** previews the visible specification. Saved state: `shade`, `lacquer`, `hardware` (names), `yaw`, `pitch` (radians).
- [Echo](echo.js) — Draw across the piano roll or focus it and use left/right for step, up/down for pitch, Delete for rest. **Harmonize** previews the score. Saved state: `tempo` (bpm), `steps` (16 eighth notes by name, `null` for rests).

The two wings share one scene: controls on the left change the right-hand canvas. In a single view the same controls move alongside or below the work. Saving state does not send a chat message. The user reviews the proposal before sending it.
