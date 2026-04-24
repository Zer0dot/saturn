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

/// Positions for every node on the canvas (agents *and* effects). Keyed by
/// node id. Effects are inserted with default physics fields — they have a
/// position but don't participate in the force sim (sim iterates only over
/// agent ids from `GraphState.nodes`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NodePositions {
    pub positions: HashMap<String, Position>,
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
