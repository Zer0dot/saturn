//! Preserve the top visible row through a prepend or tail replacement. Row
//! timestamps need not be unique; tool runs may regroup at a page boundary.
use super::items::DisplayItem;
use wasm_bindgen::JsCast;

impl DisplayItem {
    fn sequences(&self, out: &mut Vec<String>) {
        use DisplayItem::*;
        match self {
            UserMsg { entry, .. } | AssistantMsg(entry) | SystemMsg(entry) | AgentMsg(entry, _) => {
                out.extend(entry.seq.map(|s| s.to_string()));
            }
            ToolUse {
                call_entry,
                result_entry,
                ..
            } => {
                for row in call_entry.iter().chain(result_entry.as_deref()) {
                    out.extend(row.seq.map(|s| s.to_string()));
                }
            }
            ToolUseBatch { items, .. } => {
                for item in items {
                    for row in item.call_entry.iter().chain(&item.result_entry) {
                        out.extend(row.seq.map(|s| s.to_string()));
                    }
                }
            }
            ToolUseGroup { items, .. } => items.iter().for_each(|item| item.sequences(out)),
            Scene { .. } | IntegrationEmbeds { .. } => {}
        }
    }

    pub(super) fn anchor_ids(&self, key: &str) -> String {
        let mut ids = Vec::new();
        self.sequences(&mut ids);
        if ids.is_empty() {
            format!("key:{key}")
        } else {
            ids.join(" ")
        }
    }
}

#[derive(Clone)]
pub(super) struct Anchor {
    id: String,
    offset: f64,
}

fn rows(container: &web_sys::Element) -> impl Iterator<Item = (web_sys::Element, String)> {
    let nodes = container
        .query_selector_all(":scope > [data-history-anchor]")
        .ok();
    nodes.into_iter().flat_map(|nodes| {
        (0..nodes.length()).filter_map(move |index| {
            let row = nodes.item(index)?.dyn_into::<web_sys::Element>().ok()?;
            let ids = row.get_attribute("data-history-anchor")?;
            Some((row, ids))
        })
    })
}

impl Anchor {
    pub(super) fn capture(sid: &str) -> Option<Self> {
        let container = saturn_app_client::dom::element::<web_sys::Element>(sid)?;
        let bounds = container.get_bounding_client_rect();
        rows(&container).find_map(|(row, ids)| {
            let rect = row.get_bounding_client_rect();
            if rect.bottom() <= bounds.top() || rect.top() >= bounds.bottom() {
                return None;
            }
            let id = if ids.starts_with("key:") {
                ids
            } else {
                ids.split_whitespace().next()?.to_owned()
            };
            Some(Self {
                id,
                offset: rect.top() - bounds.top(),
            })
        })
    }

    fn matches(&self, ids: &str) -> bool {
        if ids.starts_with("key:") {
            ids == self.id
        } else {
            ids.split_whitespace().any(|id| id == self.id)
        }
    }

    fn restored_top(&self, top: i32, offset: f64) -> i32 {
        top.saturating_add((offset - self.offset).round() as i32)
    }

    pub(super) fn restore(&self, container: &web_sys::Element) -> bool {
        let Some((row, _)) = rows(container).find(|(_, ids)| self.matches(ids)) else {
            return false;
        };
        let offset =
            row.get_bounding_client_rect().top() - container.get_bounding_client_rect().top();
        container.set_scroll_top(self.restored_top(container.scroll_top(), offset));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepending_and_regrouping_keep_the_readers_offset() {
        let anchor = Anchor {
            id: "32".into(),
            offset: -30.0,
        };
        assert!(anchor.matches("15 32 71"));
        assert!(!anchor.matches("132 320"));
        assert_eq!(anchor.restored_top(90, 170.0), 290);
        // Native scroll anchoring may already have compensated.
        assert_eq!(anchor.restored_top(290, -30.0), 290);
    }
}
