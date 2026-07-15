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
    /// True once the WS `Welcome` snapshot (or bootstrap fallback timeout)
    /// arrived; before that, positions are seeded ring fallbacks, not the
    /// saved layout. Auto-fit and the force sim's agent tick gate on this.
    pub authoritative: bool,
    /// True once the first WS `Welcome` snapshot was consumed (applied, or
    /// nothing restorable). Distinct from `authoritative` (which the fallback
    /// timeout also flips); reconnect Welcomes check this so sim-drifted
    /// nodes don't snap back.
    pub seeded: bool,
    /// True after auto-fit wrote its initial camera. GraphLayer stays empty
    /// until then, or nodes paint at the default transform and visibly jump.
    /// Set in the same write as the camera so one paint sees both.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moving(x: f64, y: f64) -> Position {
        Position {
            x,
            y,
            vx: 3.0,
            vy: -2.0,
            ..Default::default()
        }
    }

    #[test]
    fn upsert_xy_preserves_velocity() {
        let mut np = NodePositions::default();
        np.insert("a".into(), moving(1.0, 2.0));
        np.upsert_xy("a".into(), 10.0, 20.0);
        let p = &np.positions["a"];
        assert_eq!((p.x, p.y), (10.0, 20.0));
        assert_eq!((p.vx, p.vy), (3.0, -2.0));
    }

    #[test]
    fn snap_xy_zeroes_velocity() {
        let mut np = NodePositions::default();
        np.insert("a".into(), moving(1.0, 2.0));
        np.snap_xy("a".into(), 10.0, 20.0);
        let p = &np.positions["a"];
        assert_eq!((p.x, p.y), (10.0, 20.0));
        assert_eq!((p.vx, p.vy), (0.0, 0.0));
    }

    #[test]
    fn snap_xy_inserts_when_absent() {
        let mut np = NodePositions::default();
        np.snap_xy("a".into(), 5.0, 6.0);
        assert_eq!(np.xy("a"), Some((5.0, 6.0)));
    }

    #[test]
    fn rekey_migrates_entry_preserving_coords() {
        let mut np = NodePositions::default();
        np.insert("local-1".into(), Position::at(7.0, 8.0));
        np.rekey("local-1", "uuid-1");
        assert!(!np.positions.contains_key("local-1"));
        assert_eq!(np.xy("uuid-1"), Some((7.0, 8.0)));
    }

    #[test]
    fn rekey_missing_old_id_keeps_existing_entry() {
        let mut np = NodePositions::default();
        np.insert("uuid-1".into(), Position::at(7.0, 8.0));
        np.rekey("local-1", "uuid-1");
        assert_eq!(np.xy("uuid-1"), Some((7.0, 8.0)));
    }

    #[test]
    fn rekey_for_broadcast_reports_migrated_placement_with_pin() {
        let mut np = NodePositions::default();
        np.insert(
            "local-1".into(),
            Position {
                pinned: true,
                ..Position::at(7.0, 8.0)
            },
        );
        let out = np.rekey_for_broadcast("local-1", "uuid-1");
        assert_eq!(out, Some((7.0, 8.0, true)));
        assert!(!np.positions.contains_key("local-1"));
        assert_eq!(np.xy("uuid-1"), Some((7.0, 8.0)));
    }

    #[test]
    fn rekey_for_broadcast_reads_back_echo_migrated_entry() {
        // SSE spawn echo already moved the entry to the UUID: the rekey no-ops
        // but the placement still comes back so the broadcast isn't lost.
        let mut np = NodePositions::default();
        np.insert("uuid-1".into(), Position::at(7.0, 8.0));
        assert_eq!(
            np.rekey_for_broadcast("local-1", "uuid-1"),
            Some((7.0, 8.0, false))
        );
    }

    #[test]
    fn rekey_for_broadcast_none_when_no_entry_exists() {
        let mut np = NodePositions::default();
        assert_eq!(np.rekey_for_broadcast("local-1", "uuid-1"), None);
    }
}
