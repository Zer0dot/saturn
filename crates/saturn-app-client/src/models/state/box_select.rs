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
    let mut statuses = statuses.into_iter().peekable();
    statuses.peek()?;
    if statuses.all(|s| matches!(s, AgentStatus::Terminated)) {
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
    use AgentStatus::*;

    fn anchor(x: f64, y: f64, side: MenuSide) -> Option<BoxMenuAnchor> {
        Some(BoxMenuAnchor { x, y, side })
    }

    fn selected(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn geometry_helpers() {
        let expected = WorldRect {
            min_x: 1.0,
            min_y: 2.0,
            max_x: 3.0,
            max_y: 4.0,
        };
        for (a, b) in [
            ((1.0, 2.0), (3.0, 4.0)),
            ((3.0, 2.0), (1.0, 4.0)),
            ((1.0, 4.0), (3.0, 2.0)),
            ((3.0, 4.0), (1.0, 2.0)),
        ] {
            assert_eq!(normalize_rect(a, b), expected);
        }

        let rect = normalize_rect((0.0, 0.0), (10.0, 10.0));
        for (x, y, inside) in [
            (0.0, 0.0, true),
            (10.0, 10.0, true),
            (5.0, 5.0, true),
            (10.1, 5.0, false),
            (5.0, -0.1, false),
        ] {
            assert_eq!(contains_center(&rect, x, y), inside, "({x}, {y})");
        }

        for (end, drag) in [
            ((4.9, 0.0), false),
            ((5.0, 0.0), true),
            ((4.0, 3.0), true),
            ((3.0, 3.0), false),
        ] {
            assert_eq!(drag_exceeds_threshold((0.0, 0.0), end), drag, "{end:?}");
        }

        assert_eq!(menu_side(0.0, 10.0), MenuSide::Right);
        assert_eq!(menu_side(10.0, 0.0), MenuSide::Left);
        assert_eq!(menu_side(5.0, 5.0), MenuSide::Right);

        // Drag (100,50)->(300,250) at zoom 2 covers world (0,0)-(100,100).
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
    fn menu_action_restores_only_all_terminated_selections() {
        let delete = Some(BoxMenuAction::Delete);
        let cases: [(&[AgentStatus], Option<BoxMenuAction>); 5] = [
            (&[Idle, Executing, Errored, Reconnecting], delete),
            (&[Terminated, Terminated], Some(BoxMenuAction::Restore)),
            (&[Terminated, Idle], delete),
            (&[Errored], delete),
            (&[], None),
        ];
        for (statuses, want) in cases {
            assert_eq!(menu_action(statuses), want, "{statuses:?}");
        }
    }

    #[test]
    fn delete_partition_splits_live_from_lingering() {
        // Reconnecting is live: mid-turn retry, not a terminated state.
        let split = delete_partition([
            ("a".to_string(), Idle, false),
            ("b".to_string(), Terminated, false),
            ("c".to_string(), Executing, true),
            ("d".to_string(), Errored, false),
            ("e".to_string(), Reconnecting, false),
            ("f".to_string(), Terminated, true),
        ]);
        let target = |id: &str, ephemeral| DeleteTarget {
            id: id.into(),
            ephemeral,
        };
        assert_eq!(
            split,
            DeletePartition {
                live: vec![
                    target("a", false),
                    target("c", true),
                    target("d", false),
                    target("e", false),
                ],
                lingering: vec![target("b", false), target("f", true)],
            }
        );
        assert!(delete_partition([("a".to_string(), Terminated, false)])
            .live
            .is_empty());
    }

    #[test]
    fn is_inactive_requires_every_field_clear() {
        // Post-drag state is drag=None + selected/menu set — still active, so
        // Escape/mousedown dismissal of an open menu keeps working.
        assert!(BoxSelectState::default().is_inactive());
        for state in [
            BoxSelectState {
                drag: Some(((0.0, 0.0), (1.0, 1.0))),
                ..Default::default()
            },
            BoxSelectState {
                selected: selected(&["a"]),
                ..Default::default()
            },
            BoxSelectState {
                menu: anchor(0.0, 0.0, MenuSide::Left),
                ..Default::default()
            },
        ] {
            assert!(!state.is_inactive(), "{state:?}");
            let mut cleared = state.clone();
            cleared.clear();
            assert!(cleared.is_inactive());
        }
    }

    #[test]
    fn begin_node_drag_keeps_selection_only_for_members() {
        let open = BoxSelectState {
            selected: selected(&["a", "b"]),
            menu: anchor(10.0, 20.0, MenuSide::Right),
            ..Default::default()
        };
        let mut member = open.clone();
        assert!(member.begin_node_drag("a"));
        assert_eq!(member, open);
        let mut outsider = open;
        assert!(!outsider.begin_node_drag("z"));
        assert!(outsider.is_inactive());
        let mut solo = BoxSelectState::default();
        assert!(!solo.begin_node_drag("a"));
        assert!(solo.is_inactive());
    }

    #[test]
    fn shift_menu_translates_open_anchor_only() {
        let mut state = BoxSelectState {
            menu: anchor(10.0, 20.0, MenuSide::Left),
            ..Default::default()
        };
        state.shift_menu(5.0, -3.0);
        assert_eq!(state.menu, anchor(15.0, 17.0, MenuSide::Left));
        let mut closed = BoxSelectState::default();
        closed.shift_menu(5.0, -3.0);
        assert!(closed.menu.is_none());
    }
}
