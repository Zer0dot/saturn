/// Sidebar node type metadata. Effect nodes were retired with Phase 4, so
/// today there's only one entry — but the indirection lets the sidebar stay
/// table-driven if we ever ship a second draggable type.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeTypeEntry {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

pub fn available_node_types() -> &'static [NodeTypeEntry] {
    &[NodeTypeEntry {
        id: "agent",
        label: "Agent",
        description: "Autonomous AI agent",
    }]
}
