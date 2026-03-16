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
