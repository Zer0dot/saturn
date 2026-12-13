//! Agent order is authoritative except where the viewer has taken control.
use super::model::{uuid, Place, SceneKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, PartialEq, Deserialize)]
pub(super) struct Catalog {
    pub user_id: String,
    pub scenes: Vec<Item>,
}
#[derive(Clone, PartialEq, Deserialize)]
pub(super) struct Item {
    pub scene_id: String,
    pub title: String,
    pub revision: i64,
    pub height: Option<i32>,
    pub placement: Place,
    pub status: String,
}
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Mode {
    Active,
    Minimized,
    Dismissed,
}
#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
struct Preference {
    place: Option<Place>,
    height: Option<i32>,
    slot: Option<usize>,
    mode: Option<Mode>,
    pinned: bool,
}
#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
pub(super) struct Preferences(BTreeMap<String, Preference>);
#[derive(Clone, PartialEq)]
pub(super) struct Tile {
    pub owner: SceneKey,
    pub title: String,
    pub revision: i64,
    pub place: Place,
    pub height: i32,
    pub mode: Mode,
    pub pinned: bool,
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Action {
    Move(Place),
    Up,
    Down,
    Pin,
    Minimize,
    Dismiss,
    Reset,
    Return,
    Restore,
    Drop(Place, usize),
    Resize(i32),
}
#[derive(Clone, PartialEq)]
pub(super) struct Room {
    pub user: String,
    pub agent: String,
}
impl Room {
    pub fn owns(&self, key: &SceneKey) -> bool {
        self.agent == key.agent_id && self.user == key.user_id
    }
    fn storage(&self) -> String {
        crate::canvas::scoped_key(&format!("saturn:layout:{}:{}", self.user, self.agent))
            .into_owned()
    }
}
fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}
impl Preferences {
    pub fn load(room: &Room) -> Self {
        storage()
            .and_then(|s| s.get_item(&room.storage()).ok().flatten())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self, room: &Room) -> bool {
        storage().is_some_and(|s| {
            s.set_item(&room.storage(), &serde_json::to_string(self).unwrap())
                .is_ok()
        })
    }
    pub fn arrange(&self, room: &Room, items: &[Item]) -> Vec<Tile> {
        let mut tiles = vec![];
        for side in [Place::Inline, Place::Left, Place::Right] {
            let mut auto = Vec::new();
            let mut slots = Vec::new();
            for item in items {
                let pref = self.0.get(&item.scene_id).cloned().unwrap_or_default();
                if pref.place.unwrap_or(item.placement) != side
                    || !uuid(&item.scene_id)
                    || item.status == "removed"
                {
                    continue;
                }
                let mode = pref.mode.unwrap_or(if item.status == "minimized" {
                    Mode::Minimized
                } else {
                    Mode::Active
                });
                let tile = Tile {
                    owner: SceneKey {
                        user_id: room.user.clone(),
                        agent_id: room.agent.clone(),
                        scene_id: item.scene_id.clone(),
                    },
                    title: item.title.clone(),
                    revision: item.revision,
                    place: side,
                    height: pref.height.or(item.height).unwrap_or(384).clamp(180, 1200),
                    mode,
                    pinned: pref.pinned,
                };
                if let Some(pos) = pref.slot.filter(|_| mode != Mode::Dismissed) {
                    slots.push((pos, tile))
                } else if mode == Mode::Dismissed {
                    tiles.push(tile)
                } else {
                    auto.push(tile)
                }
            }
            slots.sort_by_key(|s| s.0);
            for (index, tile) in slots {
                auto.insert(index.min(auto.len()), tile);
            }
            tiles.extend(auto);
        }
        tiles
    }
    pub fn change(&mut self, tiles: &[Tile], id: &str, action: Action) {
        let Some(tile) = tiles.iter().find(|t| t.owner.scene_id == id) else {
            return;
        };
        let position = |side| {
            tiles
                .iter()
                .filter(|t| t.place == side && t.mode != Mode::Dismissed)
                .position(|t| t.owner.scene_id == id)
                .unwrap_or_default()
        };
        let here = position(tile.place);
        let p = self.0.entry(id.to_owned()).or_default();
        let (side, target) = match action {
            Action::Reset => {
                self.0.remove(id);
                return;
            }
            Action::Pin if tile.pinned => {
                p.pinned = false;
                p.slot = None;
                p.place = None;
                p.mode = None;
                return;
            }
            Action::Pin => {
                p.pinned = true;
                p.height = Some(tile.height);
                p.mode = Some(tile.mode);
                (tile.place, here)
            }
            Action::Minimize => {
                p.mode = Some(Mode::Minimized);
                return;
            }
            Action::Restore => {
                p.mode = Some(Mode::Active);
                return;
            }
            Action::Dismiss => {
                p.mode = Some(Mode::Dismissed);
                return;
            }
            Action::Resize(h) => {
                p.height = Some(h.clamp(180, 1200));
                return;
            }
            Action::Move(side) => (side, 0),
            Action::Up => (tile.place, here.saturating_sub(1)),
            Action::Down => (tile.place, here + 1),
            Action::Drop(side, index) => (side, index),
            Action::Return => return,
        };
        let mut order: Vec<_> = tiles
            .iter()
            .filter(|t| t.place == side && t.mode != Mode::Dismissed && t.owner.scene_id != id)
            .map(|t| t.owner.scene_id.as_str())
            .collect();
        order.insert(target.min(order.len()), id);
        p.place = Some(side);
        p.slot = Some(0);
        for (slot, id) in order.into_iter().enumerate() {
            if let Some(p) = self.0.get_mut(id).filter(|p| p.slot.is_some()) {
                p.slot = Some(slot);
            }
        }
    }
}

pub(super) const POLL_MS: u32 = 2000;

// Remember summaries, never programs, worker handles or network grants.
#[derive(Default)]
pub(super) struct Recent(Vec<(Room, Vec<Item>, f64)>);

impl Recent {
    pub fn remember(&mut self, room: &Room, items: Vec<Item>, now: f64) {
        self.0.retain(|(key, _, _)| key != room);
        if items.len() <= 64 {
            self.0.insert(0, (room.clone(), items, now));
            self.0.truncate(8);
        }
    }

    pub fn revisit(&self, room: &Room, now: f64) -> (Vec<Item>, u32) {
        self.0
            .iter()
            .find(|(key, _, _)| key == room)
            .filter(|(_, _, at)| (0.0..30_000.0).contains(&(now - at)))
            .map(|(_, items, at)| (items.clone(), POLL_MS.saturating_sub((now - at) as u32)))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(n: usize) -> Item {
        Item {
            scene_id: format!("431954bb-f8b8-41ef-86b6-c9f5039d2d6{n}"),
            title: n.to_string(),
            revision: 1,
            height: None,
            placement: Place::Right,
            status: "active".into(),
        }
    }
    #[test]
    fn a_warm_switch_restores_only_the_viewers_room_and_keeps_the_poll_deadline() {
        let room = Room {
            user: "u".into(),
            agent: "a".into(),
        };
        let other = Room {
            agent: "b".into(),
            ..room.clone()
        };
        let mut recent = Recent::default();
        recent.remember(&room, vec![item(1)], 100.);
        recent.remember(&other, vec![], 200.);
        assert_eq!(recent.revisit(&other, 300.).1, 1900);
        assert!(recent.revisit(&other, 300.).0.is_empty());
        let stranger = Room {
            user: "v".into(),
            ..room.clone()
        };
        assert!(recent.revisit(&stranger, 300.).0.is_empty());
        let (items, delay) = recent.revisit(&room, 300.);
        assert!(items == vec![item(1)]);
        assert_eq!(delay, 1800);
        assert_eq!(recent.revisit(&room, 2500.).1, 0);
        assert!(recent.revisit(&room, 31_000.).0.is_empty());
        recent.remember(&room, vec![item(1); 65], 500.);
        assert!(recent.revisit(&room, 600.).0.is_empty());
    }
    #[test]
    fn viewer_can_restore_a_dismissed_widget_after_the_agent_moves_it() {
        let room = Room {
            agent: "a".into(),
            user: "u".into(),
        };
        let mut items = vec![item(1), item(2)];
        let mut prefs = Preferences::default();
        let id = items[0].scene_id.clone();
        prefs.change(&prefs.arrange(&room, &items), &id, Action::Dismiss);
        items[0].revision += 1;
        items[0].placement = Place::Inline;
        items[0].status = "minimized".into();
        let tiles = prefs.arrange(&room, &items);
        assert!(tiles[0].mode == Mode::Dismissed && tiles[1].mode == Mode::Active);
        prefs.change(&tiles, &id, Action::Restore);
        let tiles = prefs.arrange(&room, &items);
        assert!(tiles[0].place == Place::Inline && tiles[0].mode == Mode::Active);
        items[0].status = "removed".into();
        assert_eq!(prefs.arrange(&room, &items).len(), 1);
    }

    #[test]
    fn viewer_slots_and_sizes_survive_revisions_without_freezing_neighbors() {
        let room = Room {
            agent: "a".into(),
            user: "u".into(),
        };
        let mut items = vec![item(1), item(2), item(3)];
        let mut prefs = Preferences::default();
        let id = &items[1].scene_id.clone();
        for action in [Action::Up, Action::Pin, Action::Resize(560)] {
            prefs.change(&prefs.arrange(&room, &items), id, action);
        }
        items[1].placement = Place::Left;
        items[1].revision = 2;
        items[1].status = "minimized".into();
        items.swap(0, 2);
        let loaded: Preferences =
            serde_json::from_str(&serde_json::to_string(&prefs).unwrap()).unwrap();
        let tiles = loaded.arrange(&room, &items);
        assert_eq!(
            tiles.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["2", "3", "1"]
        );
        assert!(
            tiles[0].pinned
                && tiles[0].height == 560
                && tiles[0].revision == 2
                && tiles[0].mode == Mode::Active
        );
        prefs.change(&tiles, id, Action::Reset);
        let tiles = prefs.arrange(&room, &items);
        assert!(tiles[0].place == Place::Left && tiles[0].mode == Mode::Minimized);
    }
}
