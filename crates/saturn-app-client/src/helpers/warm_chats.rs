//! Keeps this window's detail subscriptions on the chats worth keeping warm.
//! Both UIs drive it only through `ui.selected_node`.

use dioxus::prelude::*;

use crate::net::sse::{sync_subscriptions, SseSignals};

/// Server rows fetched; the rail shows the first five that resolve to live agents.
const RECENT_FETCH_LIMIT: u32 = 20;

pub fn use_warm_chats(ctx: SseSignals) {
    let user = use_memo(move || ctx.current_user.read().id());
    use_recent_sends(ctx, user);
    use_wanted(ctx, user);
}

fn use_wanted(ctx: SseSignals, user: Memo<Option<String>>) {
    let mut warm = ctx.warm;
    let selected = use_memo(move || ctx.ui.read().selected_node.clone());
    use_effect(move || {
        if let Some(id) = selected() {
            warm.write().open(&id);
        }
    });
    let wanted = use_memo(move || {
        let asks = ctx
            .ask_user
            .read()
            .questions_for_user(user.read().as_deref());
        warm.read().choose(
            selected.read().as_deref(),
            asks.iter().map(|ask| ask.agent_id.as_str()),
            &ctx.recent_sends.read().agents,
            &ctx.drafts.read(),
            &ctx.graph.read(),
        )
    });
    use_effect(move || {
        warm.write().wanted = wanted();
        sync_subscriptions(ctx);
    });
}

/// Loads the user's send-ordered Recent; SSE keeps it live between reads.
fn use_recent_sends(ctx: SseSignals, user: Memo<Option<String>>) {
    let mut recent = ctx.recent_sends;
    // A memo, not the signal: the loader must not re-trigger itself.
    let stale = use_memo(move || recent.read().stale);
    use_effect(move || {
        let _stale = stale();
        let Some(user_id) = user() else {
            return;
        };
        let ticket = recent.write().begin_fetch(&user_id);
        spawn(async move {
            if let Ok(agents) = crate::net::api::fetch_recent_sends(RECENT_FETCH_LIMIT).await {
                recent.write().apply_fetch(ticket, &user_id, agents);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentNode, AgentStatus, PendingQuestion, User};
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::RefCell;

    thread_local! {
        static CTX: RefCell<Option<SseSignals>> = const { RefCell::new(None) };
    }

    fn root() -> Element {
        let ctx = SseSignals::provide_defaults();
        // Without the Recent loader, which needs a browser.
        use_wanted(ctx, use_memo(move || ctx.current_user.read().id()));
        CTX.with(|slot| *slot.borrow_mut() = Some(ctx));
        rsx! {}
    }

    /// Runs `change` and returns the set the hook then wants.
    fn step(dom: &mut VirtualDom, change: impl FnOnce(&mut SseSignals)) -> Vec<String> {
        let mut ctx = CTX.with(|slot| slot.borrow().unwrap());
        dom.in_runtime(|| change(&mut ctx));
        dom.render_immediate(&mut NoOpMutations);
        dom.in_runtime(|| ctx.warm.peek().wanted.clone())
    }

    /// The hook over three live agents, with "u" signed in.
    fn mounted() -> VirtualDom {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let wanted = step(&mut dom, |ctx| {
            for id in ["a", "b", "c"] {
                let node = AgentNode::new(id.into(), id.into(), None, None, None);
                ctx.graph.write().nodes.insert(id.into(), node);
            }
            ctx.current_user.write().user = Some(User {
                id: "u".into(),
                ..Default::default()
            });
        });
        assert!(wanted.is_empty());
        dom
    }

    #[test]
    fn selecting_in_either_ui_warms_the_chat_until_its_agent_terminates() {
        let mut dom = mounted();
        let ids = ["a", "b", "c"];
        for (n, id) in ids.into_iter().enumerate() {
            let wanted = step(&mut dom, |ctx| {
                ctx.ui.write().selected_node = Some(id.into());
            });
            assert_eq!(wanted, ids[..=n]);
        }
        let wanted = step(&mut dom, |ctx| {
            ctx.graph.write().nodes.get_mut("a").unwrap().status = AgentStatus::Terminated;
            ctx.ui.write().selected_node = None;
        });
        assert_eq!(wanted, ["b", "c"]);
    }

    #[test]
    fn recent_sends_own_asks_and_drafts_are_warm_without_opening_them() {
        let mut dom = mounted();
        let ask = |agent: &str, user: &str| PendingQuestion {
            agent_id: agent.into(),
            agent_title: agent.into(),
            callback_id: agent.into(),
            question: "?".into(),
            options: vec![],
            sub_questions: vec![],
            target_user: Some(user.into()),
            purpose: None,
            created_at: 1.0,
        };
        let wanted = step(&mut dom, |ctx| {
            ctx.recent_sends.write().agents = vec!["b".into()];
        });
        assert_eq!(wanted, ["b"]);
        let wanted = step(&mut dom, |ctx| {
            ctx.ask_user.write().pending = vec![ask("a", "u"), ask("c", "someone else")];
        });
        assert_eq!(wanted, ["a", "b"]);
        let wanted = step(&mut dom, |ctx| {
            ctx.drafts.write().set_chat_text("c", "unsent".into());
        });
        assert_eq!(wanted, ["a", "b", "c"]);
        let wanted = step(&mut dom, |ctx| {
            ctx.recent_sends.write().agents.clear();
            ctx.ask_user.write().pending.clear();
        });
        assert_eq!(wanted, ["c"]);
    }
}
