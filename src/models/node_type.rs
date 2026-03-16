use std::f64::consts::PI;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NodeCategory {
    Agent,
    // Effect,  — Phase 1 later
    // Trigger, — Phase 2
}

impl NodeCategory {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Agent => "Agents",
        }
    }

    pub fn ports(&self) -> &'static [PortDef] {
        match self {
            Self::Agent => &[
                PortDef { id: "msg-in", kind: PortKind::MessageIn, angle: PI },
                PortDef { id: "msg-out", kind: PortKind::MessageOut, angle: 0.0 },
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PortKind {
    MessageIn,
    MessageOut,
}

impl PortKind {
    /// Whether a connection from `self` to `target` is valid (directional).
    pub fn can_connect_to(self, target: PortKind) -> bool {
        matches!((self, target), (PortKind::MessageOut, PortKind::MessageIn))
    }

    /// Whether these two ports can form a connection in either direction.
    pub fn can_connect_either(self, other: PortKind) -> bool {
        self.can_connect_to(other) || other.can_connect_to(self)
    }

    pub fn color(&self) -> &'static str {
        match self {
            Self::MessageIn => "#0d9488",
            Self::MessageOut => "#3b82f6",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PortDef {
    pub id: &'static str,
    pub kind: PortKind,
    pub angle: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeTypeEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub category: NodeCategory,
    pub description: &'static str,
}

pub fn available_node_types() -> &'static [NodeTypeEntry] {
    &[NodeTypeEntry {
        id: "agent",
        label: "Agent",
        category: NodeCategory::Agent,
        description: "Autonomous AI agent",
    }]
}
