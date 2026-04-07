//! LocalStorage persistence for canvas layout (node + effect positions).
//!
//! Storage schema (key: `ams-viz:layout`):
//! ```json
//! {
//!   "version": 1,
//!   "nodes":   { "<agent_id>": [x, y] },
//!   "effects": { "<effect_id>": [x, y] }
//! }
//! ```
//!
//! All operations are best-effort: missing window, unavailable storage,
//! malformed JSON, or quota errors all silently fall back to defaults. The
//! visualizer must remain functional without localStorage.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::models::GraphState;

const STORAGE_KEY: &str = "ams-viz:layout";
const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredLayout {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub nodes: HashMap<String, (f64, f64)>,
    #[serde(default)]
    pub effects: HashMap<String, (f64, f64)>,
}

/// Read and deserialize the stored layout. Returns an empty layout on any
/// error (no storage, missing key, parse failure, wrong version).
pub fn load_layout() -> StoredLayout {
    let Some(storage) = local_storage() else {
        return StoredLayout::default();
    };
    let Ok(Some(raw)) = storage.get_item(STORAGE_KEY) else {
        return StoredLayout::default();
    };
    match serde_json::from_str::<StoredLayout>(&raw) {
        Ok(layout) if layout.version == SCHEMA_VERSION => layout,
        _ => StoredLayout::default(),
    }
}

/// Serialize and write the current positions of all nodes and effects.
/// Silently ignores any error.
pub fn save_layout(graph: &GraphState) {
    let Some(storage) = local_storage() else { return };
    let layout = StoredLayout {
        version: SCHEMA_VERSION,
        nodes: graph.nodes.iter()
            .map(|(id, n)| (id.clone(), (n.x, n.y)))
            .collect(),
        effects: graph.effects.iter()
            .map(|(id, e)| (id.clone(), (e.x, e.y)))
            .collect(),
    };
    if let Ok(json) = serde_json::to_string(&layout) {
        let _ = storage.set_item(STORAGE_KEY, &json);
    }
}

/// Rename a single ID across the stored layout (both node and effect maps).
/// Used when a local-* draft is replaced with its server-assigned UUID.
pub fn migrate_node_id(old_id: &str, new_id: &str) {
    let Some(storage) = local_storage() else { return };
    let mut layout = load_layout();
    let mut dirty = false;
    if let Some(pos) = layout.nodes.remove(old_id) {
        layout.nodes.insert(new_id.to_string(), pos);
        dirty = true;
    }
    if let Some(pos) = layout.effects.remove(old_id) {
        layout.effects.insert(new_id.to_string(), pos);
        dirty = true;
    }
    if dirty {
        layout.version = SCHEMA_VERSION;
        if let Ok(json) = serde_json::to_string(&layout) {
            let _ = storage.set_item(STORAGE_KEY, &json);
        }
    }
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}
