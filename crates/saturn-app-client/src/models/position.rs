use std::collections::HashMap;

/// Physical node state. Lives in its own signal (`NodePositions`) so 60Hz
/// drag/sim writes don't invalidate topology-only `GraphState` subscribers.
#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    pub x: f64,
    pub y: f64,
    pub vx: f64,
    pub vy: f64,
    pub mass: f64,
    pub pinned: bool,
}

impl Default for Position {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            vx: 0.0,
            vy: 0.0,
            mass: 1.0,
            pinned: false,
        }
    }
}

impl Position {
    /// Fresh position at (x, y) with default physics.
    pub fn at(x: f64, y: f64) -> Self {
        Self {
            x,
            y,
            ..Self::default()
        }
    }
}

/// Positions for every agent node on the canvas, keyed by agent id.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodePositions {
    pub positions: HashMap<String, Position>,
    /// Welcome snapshot (or fallback timeout) arrived; gates auto-fit and sim.
    pub authoritative: bool,
    /// First Welcome consumed; reconnect Welcomes then leave drifted nodes be.
    pub seeded: bool,
    /// Auto-fit wrote its camera in this same write; GraphLayer waits on it.
    pub display_ready: bool,
}

impl NodePositions {
    pub fn xy(&self, id: &str) -> Option<(f64, f64)> {
        self.positions.get(id).map(|p| (p.x, p.y))
    }

    /// Upsert x/y only, preserving velocity/mass/pinned so mid-session remote
    /// position echoes don't clobber sim drift.
    pub fn upsert_xy(&mut self, id: String, x: f64, y: f64) {
        self.positions
            .entry(id)
            .and_modify(|p| {
                p.x = x;
                p.y = y;
            })
            .or_insert_with(|| Position::at(x, y));
    }

    /// Snap to a stored position and kill momentum — Welcome layout restore
    /// must not keep pre-snap velocity or nodes lurch after the snap.
    pub fn snap_xy(&mut self, id: String, x: f64, y: f64) {
        let p = self.positions.entry(id).or_default();
        p.x = x;
        p.y = y;
        p.vx = 0.0;
        p.vy = 0.0;
    }

    /// Re-key an entry (local draft id → server UUID), preserving the position.
    pub fn rekey(&mut self, old_id: &str, new_id: &str) {
        if let Some(pos) = self.positions.remove(old_id) {
            self.positions.insert(new_id.to_string(), pos);
        }
    }

    /// Re-key a draft entry to its server id, returning `(x, y, pinned)` for
    /// the placement broadcast. Reads back post-rekey: an entry the SSE spawn
    /// echo already migrated still gets persisted.
    pub fn rekey_for_broadcast(&mut self, old_id: &str, new_id: &str) -> Option<(f64, f64, bool)> {
        self.rekey(old_id, new_id);
        self.positions.get(new_id).map(|p| (p.x, p.y, p.pinned))
    }

    pub fn insert(&mut self, id: String, pos: Position) {
        self.positions.insert(id, pos);
    }

    /// Rigid group translate for a drag: pins + kills momentum on each moved
    /// node. Absent ids are skipped, never created — a node removed mid-drag
    /// must not respawn at the origin. Returns final coords for broadcast.
    pub fn translate_group<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a String>,
        dx: f64,
        dy: f64,
    ) -> Vec<(String, f64, f64)> {
        let mut moved = Vec::new();
        for id in ids {
            let Some(p) = self.positions.get_mut(id) else {
                continue;
            };
            p.x += dx;
            p.y += dy;
            p.vx = 0.0;
            p.vy = 0.0;
            p.pinned = true;
            moved.push((id.clone(), p.x, p.y));
        }
        moved
    }

    /// Drag-end counterpart: unpin + kill momentum so physics resumes cleanly.
    /// Returns final coords for broadcast.
    pub fn release_group<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a String>,
    ) -> Vec<(String, f64, f64)> {
        let mut released = Vec::new();
        for id in ids {
            let Some(p) = self.positions.get_mut(id) else {
                continue;
            };
            p.vx = 0.0;
            p.vy = 0.0;
            p.pinned = false;
            released.push((id.clone(), p.x, p.y));
        }
        released
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moving(x: f64, y: f64) -> Position {
        Position {
            vx: 3.0,
            vy: -2.0,
            ..Position::at(x, y)
        }
    }

    fn positions(entries: &[(&str, Position)]) -> NodePositions {
        NodePositions {
            positions: entries
                .iter()
                .map(|(id, p)| (id.to_string(), p.clone()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn remote_echo_keeps_velocity_but_snap_kills_it() {
        let mut np = positions(&[("a", moving(1.0, 2.0)), ("b", moving(1.0, 2.0))]);
        np.upsert_xy("a".into(), 10.0, 20.0);
        np.snap_xy("b".into(), 10.0, 20.0);
        np.snap_xy("c".into(), 5.0, 6.0);
        assert_eq!(np.positions["a"], moving(10.0, 20.0));
        assert_eq!(np.positions["b"], Position::at(10.0, 20.0));
        assert_eq!(np.positions["c"], Position::at(5.0, 6.0));
    }

    #[test]
    fn rekey_migrates_entries_and_reports_the_placement() {
        let pinned = Position {
            pinned: true,
            ..Position::at(7.0, 8.0)
        };
        let mut np = positions(&[("local-1", pinned), ("uuid-2", Position::at(1.0, 2.0))]);
        assert_eq!(
            np.rekey_for_broadcast("local-1", "uuid-1"),
            Some((7.0, 8.0, true))
        );
        // The SSE spawn echo already migrated the entry: still report it.
        assert_eq!(
            np.rekey_for_broadcast("local-2", "uuid-2"),
            Some((1.0, 2.0, false))
        );
        assert_eq!(np.rekey_for_broadcast("local-3", "uuid-3"), None);
        let mut keys: Vec<&String> = np.positions.keys().collect();
        keys.sort();
        assert_eq!(keys, ["uuid-1", "uuid-2"]);
    }

    #[test]
    fn group_drag_pins_moves_rigidly_and_releases_without_creating_nodes() {
        let mut np = positions(&[("a", moving(0.0, 0.0)), ("b", moving(10.0, 5.0))]);
        let ids = ["a".to_string(), "b".to_string(), "gone".to_string()];
        np.translate_group(&ids, 3.0, -1.0);
        let moved = np.translate_group(&ids, -0.5, 2.5);
        assert_eq!(
            moved,
            [("a".to_string(), 2.5, 1.5), ("b".to_string(), 12.5, 6.5)]
        );
        let held = Position {
            pinned: true,
            ..Position::at(2.5, 1.5)
        };
        assert_eq!(np.positions["a"], held);
        assert!(!np.positions.contains_key("gone"));
        let a = np.positions.get_mut("a").unwrap();
        (a.vx, a.vy) = (3.0, -2.0);
        let released = np.release_group(&ids);
        assert_eq!(released, moved);
        assert_eq!(np.positions["a"], Position::at(2.5, 1.5));
        assert_eq!(np.positions.len(), 2);
    }
}
