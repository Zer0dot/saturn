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
    /// saved layout. The auto-fit effect gates on this.
    pub authoritative: bool,
    /// True once the first WS `Welcome` applied server-persisted positions.
    /// Distinct from `authoritative` (which the fallback timeout also flips);
    /// reconnect Welcomes check this so sim-drifted nodes don't snap back.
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

    /// Upsert x/y only, preserving velocity/mass/pinned so SSE spawn events
    /// don't clobber sim drift.
    pub fn upsert_xy(&mut self, id: String, x: f64, y: f64) {
        self.positions
            .entry(id)
            .and_modify(|p| {
                p.x = x;
                p.y = y;
            })
            .or_insert_with(|| Position::at(x, y));
    }

    pub fn insert(&mut self, id: String, pos: Position) {
        self.positions.insert(id, pos);
    }
}
