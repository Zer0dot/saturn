//! Shift+drag rectangle selection: marquee state, hit-test helpers, and the
//! one-action (Delete/Restore) menu decision.

use std::collections::HashSet;

use crate::models::AgentStatus;

/// All coords are canvas element (screen) space; hit tests convert to world
/// via `Camera::screen_to_world`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BoxSelectState {
    /// In-flight drag: (start, current) corners.
    pub drag: Option<((f64, f64), (f64, f64))>,
    /// Node ids captured at drag end; empty when nothing is selected.
    pub selected: HashSet<String>,
    /// Anchor of the open action menu; `None` when closed.
    pub menu: Option<BoxMenuAnchor>,
}

impl BoxSelectState {
    pub fn is_inactive(&self) -> bool {
        self.drag.is_none() && self.selected.is_empty() && self.menu.is_none()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Node press: a selected node becomes a group-drag handle (selection and
    /// menu survive); any other node dismisses the selection. Returns whether
    /// the press starts a group drag.
    pub fn begin_node_drag(&mut self, node_id: &str) -> bool {
        if self.selected.contains(node_id) {
            return true;
        }
        if !self.is_inactive() {
            self.clear();
        }
        false
    }

    /// Translates the open menu anchor (canvas-frame coords); no-op when closed.
    pub fn shift_menu(&mut self, dx: f64, dy: f64) {
        if let Some(anchor) = self.menu.as_mut() {
            anchor.x += dx;
            anchor.y += dy;
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoxMenuAnchor {
    pub x: f64,
    pub y: f64,
    pub side: MenuSide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSide {
    Right,
    Left,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxMenuAction {
    Delete,
    Restore,
}

/// Axis-aligned selection rect; corner order normalized.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldRect {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

pub fn normalize_rect(a: (f64, f64), b: (f64, f64)) -> WorldRect {
    WorldRect {
        min_x: a.0.min(b.0),
        min_y: a.1.min(b.1),
        max_x: a.0.max(b.0),
        max_y: a.1.max(b.1),
    }
}

/// Inclusive AABB test against a node center.
pub fn contains_center(rect: &WorldRect, x: f64, y: f64) -> bool {
    x >= rect.min_x && x <= rect.max_x && y >= rect.min_y && y <= rect.max_y
}

/// Complement of the 5px node-click test: at or past 5px it's a drag.
pub fn drag_exceeds_threshold(start: (f64, f64), end: (f64, f64)) -> bool {
    let dx = end.0 - start.0;
    let dy = end.1 - start.1;
    dx * dx + dy * dy >= 25.0
}

/// Menu sits beside the corner the mouse dragged to; a rightward drag ends on
/// a right corner (tie counts as rightward).
pub fn menu_side(start_x: f64, end_x: f64) -> MenuSide {
    if end_x >= start_x {
        MenuSide::Right
    } else {
        MenuSide::Left
    }
}

/// Restore only when every selected agent is terminated; any live agent
/// (mixed included) means Delete. Empty selection has no action.
pub fn menu_action<'a>(
    statuses: impl IntoIterator<Item = &'a AgentStatus>,
) -> Option<BoxMenuAction> {
    let mut any = false;
    let mut all_terminated = true;
    for status in statuses {
        any = true;
        if !matches!(status, AgentStatus::Terminated) {
            all_terminated = false;
        }
    }
    if !any {
        None
    } else if all_terminated {
        Some(BoxMenuAction::Restore)
    } else {
        Some(BoxMenuAction::Delete)
    }
}

/// One agent targeted by a box-select Delete click. Ephemeral forks are never
/// restorable, so their removal also purges drafts + card state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteTarget {
    pub id: String,
    pub ephemeral: bool,
}

/// A Delete click's selection split: `live` agents get a terminate call;
/// `lingering` (already-terminated grey) ones are dismissed client-side only.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeletePartition {
    pub live: Vec<DeleteTarget>,
    pub lingering: Vec<DeleteTarget>,
}

pub fn delete_partition(
    selected: impl IntoIterator<Item = (String, AgentStatus, bool)>,
) -> DeletePartition {
    let mut split = DeletePartition::default();
    for (id, status, ephemeral) in selected {
        let target = DeleteTarget { id, ephemeral };
        if matches!(status, AgentStatus::Terminated) {
            split.lingering.push(target);
        } else {
            split.live.push(target);
        }
    }
    split
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Camera;

    #[test]
    fn normalize_rect_orders_corners_for_all_four_drag_directions() {
        let expected = WorldRect {
            min_x: 1.0,
            min_y: 2.0,
            max_x: 3.0,
            max_y: 4.0,
        };
        assert_eq!(normalize_rect((1.0, 2.0), (3.0, 4.0)), expected); // SE
        assert_eq!(normalize_rect((3.0, 2.0), (1.0, 4.0)), expected); // SW
        assert_eq!(normalize_rect((1.0, 4.0), (3.0, 2.0)), expected); // NE
        assert_eq!(normalize_rect((3.0, 4.0), (1.0, 2.0)), expected); // NW
    }

    #[test]
    fn contains_center_is_inclusive_on_boundary() {
        let rect = normalize_rect((0.0, 0.0), (10.0, 10.0));
        assert!(contains_center(&rect, 0.0, 0.0));
        assert!(contains_center(&rect, 10.0, 10.0));
        assert!(contains_center(&rect, 5.0, 5.0));
        assert!(!contains_center(&rect, 10.1, 5.0));
        assert!(!contains_center(&rect, 5.0, -0.1));
    }

    #[test]
    fn drag_threshold_click_below_five_px_is_not_a_drag() {
        assert!(!drag_exceeds_threshold((0.0, 0.0), (4.9, 0.0)));
        assert!(drag_exceeds_threshold((0.0, 0.0), (5.0, 0.0)));
        assert!(drag_exceeds_threshold((0.0, 0.0), (4.0, 3.0))); // diagonal, dist 5
        assert!(!drag_exceeds_threshold((0.0, 0.0), (3.0, 3.0))); // dist ~4.24
    }

    #[test]
    fn menu_side_follows_drag_direction_tie_is_right() {
        assert_eq!(menu_side(0.0, 10.0), MenuSide::Right);
        assert_eq!(menu_side(10.0, 0.0), MenuSide::Left);
        assert_eq!(menu_side(5.0, 5.0), MenuSide::Right);
    }

    #[test]
    fn menu_action_all_live_is_delete() {
        let statuses = [
            AgentStatus::Idle,
            AgentStatus::Executing,
            AgentStatus::Errored,
            AgentStatus::Reconnecting,
        ];
        assert_eq!(menu_action(statuses.iter()), Some(BoxMenuAction::Delete));
    }

    #[test]
    fn menu_action_all_terminated_is_restore() {
        let statuses = [AgentStatus::Terminated, AgentStatus::Terminated];
        assert_eq!(menu_action(statuses.iter()), Some(BoxMenuAction::Restore));
    }

    #[test]
    fn menu_action_mixed_is_delete() {
        let statuses = [AgentStatus::Terminated, AgentStatus::Idle];
        assert_eq!(menu_action(statuses.iter()), Some(BoxMenuAction::Delete));
    }

    #[test]
    fn menu_action_only_errored_is_delete() {
        // Errored is live (restorable states are Terminated only).
        let statuses = [AgentStatus::Errored];
        assert_eq!(menu_action(statuses.iter()), Some(BoxMenuAction::Delete));
    }

    #[test]
    fn menu_action_empty_is_none() {
        assert_eq!(menu_action(std::iter::empty()), None);
    }

    #[test]
    fn delete_partition_splits_live_from_lingering() {
        // Reconnecting is live: mid-turn retry, not a terminated state.
        let split = delete_partition([
            ("a".to_string(), AgentStatus::Idle, false),
            ("b".to_string(), AgentStatus::Terminated, false),
            ("c".to_string(), AgentStatus::Executing, true),
            ("d".to_string(), AgentStatus::Errored, false),
            ("e".to_string(), AgentStatus::Reconnecting, false),
        ]);
        let live_ids: Vec<&str> = split.live.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(live_ids, vec!["a", "c", "d", "e"]);
        assert_eq!(
            split.lingering,
            vec![DeleteTarget {
                id: "b".to_string(),
                ephemeral: false
            }]
        );
        // Ephemeral flag rides along per target.
        assert!(split.live[1].ephemeral);
        assert!(!split.live[0].ephemeral);
    }

    #[test]
    fn delete_partition_all_lingering_terminates_nothing() {
        let split = delete_partition([
            ("a".to_string(), AgentStatus::Terminated, false),
            ("b".to_string(), AgentStatus::Terminated, true),
        ]);
        assert!(split.live.is_empty());
        let lingering_ids: Vec<&str> = split.lingering.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(lingering_ids, vec!["a", "b"]);
        assert!(split.lingering[1].ephemeral);
    }

    #[test]
    fn screen_to_world_rect_selects_zoomed_center() {
        // Drag (100,50)->(300,250) at zoom 2 with camera (100,50) covers world
        // (0,0)-(100,100); a node centered at (50,50) is inside, (150,50) not.
        let camera = Camera {
            x: 100.0,
            y: 50.0,
            zoom: 2.0,
        };
        let rect = normalize_rect(
            camera.screen_to_world(100.0, 50.0),
            camera.screen_to_world(300.0, 250.0),
        );
        assert!(contains_center(&rect, 50.0, 50.0));
        assert!(!contains_center(&rect, 150.0, 50.0));
    }

    #[test]
    fn is_inactive_requires_every_field_clear() {
        // Post-drag state is drag=None + selected/menu set — still active, so
        // Escape/mousedown dismissal of an open menu keeps working.
        assert!(BoxSelectState::default().is_inactive());

        let drag_only = BoxSelectState {
            drag: Some(((0.0, 0.0), (1.0, 1.0))),
            ..Default::default()
        };
        assert!(!drag_only.is_inactive());

        let selected_only = BoxSelectState {
            selected: HashSet::from(["a".to_string()]),
            ..Default::default()
        };
        assert!(!selected_only.is_inactive());

        let menu_only = BoxSelectState {
            menu: Some(BoxMenuAnchor {
                x: 0.0,
                y: 0.0,
                side: MenuSide::Left,
            }),
            ..Default::default()
        };
        assert!(!menu_only.is_inactive());
    }

    #[test]
    fn begin_node_drag_on_member_keeps_selection_and_menu() {
        let mut state = BoxSelectState {
            selected: HashSet::from(["a".to_string(), "b".to_string()]),
            menu: Some(BoxMenuAnchor {
                x: 10.0,
                y: 20.0,
                side: MenuSide::Right,
            }),
            ..Default::default()
        };
        assert!(state.begin_node_drag("a"));
        assert_eq!(state.selected.len(), 2);
        assert!(state.menu.is_some());
    }

    #[test]
    fn begin_node_drag_on_non_member_clears() {
        let mut state = BoxSelectState {
            selected: HashSet::from(["a".to_string()]),
            menu: Some(BoxMenuAnchor {
                x: 10.0,
                y: 20.0,
                side: MenuSide::Right,
            }),
            ..Default::default()
        };
        assert!(!state.begin_node_drag("z"));
        assert!(state.is_inactive());
    }

    #[test]
    fn begin_node_drag_on_inactive_state_is_solo() {
        let mut state = BoxSelectState::default();
        assert!(!state.begin_node_drag("a"));
        assert!(state.is_inactive());
    }

    #[test]
    fn shift_menu_translates_open_anchor_only() {
        let mut state = BoxSelectState {
            menu: Some(BoxMenuAnchor {
                x: 10.0,
                y: 20.0,
                side: MenuSide::Left,
            }),
            ..Default::default()
        };
        state.shift_menu(5.0, -3.0);
        let anchor = state.menu.clone().unwrap();
        assert_eq!((anchor.x, anchor.y), (15.0, 17.0));
        assert_eq!(anchor.side, MenuSide::Left);

        let mut closed = BoxSelectState::default();
        closed.shift_menu(5.0, -3.0);
        assert!(closed.menu.is_none());
    }

    #[test]
    fn clear_resets_to_inactive() {
        let mut state = BoxSelectState {
            drag: Some(((0.0, 0.0), (10.0, 10.0))),
            selected: HashSet::from(["a".to_string()]),
            menu: Some(BoxMenuAnchor {
                x: 10.0,
                y: 10.0,
                side: MenuSide::Right,
            }),
        };
        assert!(!state.is_inactive());
        state.clear();
        assert!(state.is_inactive());
    }
}
