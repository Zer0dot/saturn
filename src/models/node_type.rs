use std::f64::consts::PI;

const HALF_PI: f64 = PI / 2.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NodeCategory {
    Agent,
    Effect,
}

impl NodeCategory {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Agent => "Agents",
            Self::Effect => "Effects",
        }
    }

    pub fn ports(&self) -> &'static [PortDef] {
        match self {
            Self::Agent => &[
                PortDef { id: "msg-in", kind: PortKind::MessageIn, angle: PI },
                PortDef { id: "msg-out", kind: PortKind::MessageOut, angle: 0.0 },
                PortDef { id: "tool-out", kind: PortKind::ToolOut, angle: HALF_PI },
            ],
            Self::Effect => &[
                PortDef { id: "tool-in", kind: PortKind::ToolIn, angle: -HALF_PI },
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PortKind {
    MessageIn,
    MessageOut,
    ToolIn,
    ToolOut,
}

impl PortKind {
    /// Whether a connection from `self` to `target` is valid (directional).
    pub fn can_connect_to(self, target: PortKind) -> bool {
        matches!(
            (self, target),
            (PortKind::MessageOut, PortKind::MessageIn)
                | (PortKind::ToolOut, PortKind::ToolIn)
        )
    }

    /// Whether these two ports can form a connection in either direction.
    pub fn can_connect_either(self, other: PortKind) -> bool {
        self.can_connect_to(other) || other.can_connect_to(self)
    }

    pub fn color(&self) -> &'static str {
        match self {
            Self::MessageIn => "#0d9488",
            Self::MessageOut => "#3b82f6",
            Self::ToolIn | Self::ToolOut => "#8b5cf6",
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

/// Find a port's kind by searching across all node categories.
pub fn find_port_kind(port_id: &str) -> Option<PortKind> {
    for cat in &[NodeCategory::Agent, NodeCategory::Effect] {
        if let Some(p) = cat.ports().iter().find(|p| p.id == port_id) {
            return Some(p.kind);
        }
    }
    None
}

pub fn available_node_types() -> &'static [NodeTypeEntry] {
    &[
        NodeTypeEntry {
            id: "agent",
            label: "Agent",
            category: NodeCategory::Agent,
            description: "Autonomous AI agent",
        },
        NodeTypeEntry {
            id: "http_effect",
            label: "HTTP",
            category: NodeCategory::Effect,
            description: "HTTP request tool",
        },
    ]
}
