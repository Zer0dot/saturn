use std::collections::HashMap;

/// Physical state of a node on the canvas. Lives in its own signal
/// (`NodePositions`) so that drag + sim writes at 60Hz don't invalidate
/// subscribers of the topology-only `GraphState` signal (AgentPanel,
/// HistoryView). See the position-signal split in CLAUDE.md.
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
    /// Fresh position at (x, y) with default physics. Use for placing new
    /// nodes via drag-from-sidebar or bootstrap fallback.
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
    /// True once we've received the viz-server `Welcome` snapshot (or the
    /// fallback bootstrap timeout has fired). Until then, the entries in
    /// `positions` are seeded ring fallbacks from `initial_position_for()`,
    /// not the user's saved layout. The auto-fit effect gates on this.
    pub authoritative: bool,
    /// True once the first WS `Welcome` has applied server-persisted
    /// positions. Distinct from `authoritative`, which the bootstrap fallback
    /// timeout flips on its own even when no Welcome ever arrives — so it
    /// can't gate the seed. Reconnect Welcomes check this to avoid snapping
    /// sim-drifted nodes back to their stored drop points (the reconnect
    /// rubber-band).
    pub seeded: bool,
    /// True after the auto-fit effect has written its initial camera. Until
    /// then GraphLayer must stay empty — otherwise nodes paint once at the
    /// default camera transform and then snap again when fit lands, which
    /// the user sees as "nodes appear in the middle, then jump." Set in the
    /// same write as the camera so the next paint sees both at once.
    pub display_ready: bool,
}

impl NodePositions {
    pub fn xy(&self, id: &str) -> Option<(f64, f64)> {
        self.positions.get(id).map(|p| (p.x, p.y))
    }

    /// Upsert a position. Preserves existing velocity/mass/pinned if the
    /// entry already exists; only x/y are overwritten. Used by SSE handlers
    /// where a spawn event shouldn't clobber whatever drift the sim has
    /// since.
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
