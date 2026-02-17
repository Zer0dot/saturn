use std::collections::HashMap;

use super::{AgentNode, Camera, Edge, HistoryEntry, WorkstreamInfo};

#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct GraphState {
    pub nodes: HashMap<String, AgentNode>,
    pub edges: Vec<Edge>,
}


impl GraphState {
    pub fn agent_count(&self) -> usize {
        self.nodes.values().filter(|n| !n.is_user_node()).count()
    }

    pub fn message_count(&self) -> u32 {
        self.edges.iter().map(|e| e.message_count).sum()
    }

    pub fn find_edge_mut(&mut self, from: &str, to: &str) -> Option<&mut Edge> {
        self.edges.iter_mut().find(|e| e.from == from && e.to == to)
    }

    pub fn ensure_edge(&mut self, from: String, to: String) -> &mut Edge {
        if let Some(idx) = self.edges.iter().position(|e| e.from == from && e.to == to) {
            &mut self.edges[idx]
        } else {
            self.edges.push(Edge::new(from, to));
            self.edges.last_mut().unwrap()
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub selected_node: Option<String>,
    pub camera: Camera,
    pub dev_panel_open: bool,
    pub dragging_node: Option<String>,
    pub pinned_node: Option<String>,
    pub panning: bool,
    pub last_mouse_x: f64,
    pub last_mouse_y: f64,
    pub mouse_down_x: f64,
    pub mouse_down_y: f64,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            selected_node: None,
            // Start with camera centered so (0,0) world is in the middle of a typical viewport
            camera: Camera { x: 500.0, y: 350.0, zoom: 1.0 },
            dev_panel_open: false,
            dragging_node: None,
            pinned_node: None,
            panning: false,
            last_mouse_x: 0.0,
            last_mouse_y: 0.0,
            mouse_down_x: 0.0,
            mouse_down_y: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimParams {
    pub repulsion_strength: f64,
    pub spring_stiffness: f64,
    pub spring_rest_length: f64,
    pub damping: f64,
    pub equilibrium_threshold: f64,
    pub workstream_attraction: f64,
    pub parent_child_attraction: f64,
    pub max_velocity: f64,
    pub node_mass: f64,
    pub pinned_mass: f64,
    pub history_batch_size: u32,
}

impl Default for SimParams {
    fn default() -> Self {
        Self {
            repulsion_strength: 300.0,
            spring_stiffness: 0.05,
            spring_rest_length: 200.0,
            damping: 0.9,
            equilibrium_threshold: 0.05,
            workstream_attraction: 0.03,
            parent_child_attraction: 0.02,
            max_velocity: 5.0,
            node_mass: 1.0,
            pinned_mass: 50.0,
            history_batch_size: 200,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct SimState {
    pub running: bool,
    pub params: SimParams,
}


#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct ConnectionState {
    pub sse_connected: bool,
    pub last_event_at: Option<f64>,
    pub reconnect_attempts: u32,
}


#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct WorkstreamState {
    pub workstreams: HashMap<String, WorkstreamInfo>,
}


impl WorkstreamState {
    pub fn count(&self) -> usize {
        self.workstreams.len()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryStreamState {
    pub buffer: Vec<(String, HistoryEntry)>,
}
