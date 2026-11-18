use std::collections::HashSet;

#[cfg(any(target_arch = "wasm32", test))]
fn key(user: &str) -> String {
    saturn_app_client::canvas::scoped_key(&format!("saturn_ui_favorites:{user}")).into_owned()
}

fn decode(raw: Option<&str>) -> HashSet<String> {
    raw.and_then(|raw| serde_json::from_str::<HashSet<String>>(raw).ok())
        .unwrap_or_default()
}

#[cfg(any(target_arch = "wasm32", test))]
fn encode(favorites: &HashSet<String>) -> String {
    let mut ids: Vec<_> = favorites.iter().collect();
    ids.sort_unstable();
    serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into())
}

pub(super) fn observe(
    requests: &mut super::state::Requests,
    user: Option<&str>,
    selected: Option<&str>,
) {
    observe_with(requests, user, selected, read);
}

fn observe_with(
    requests: &mut super::state::Requests,
    user: Option<&str>,
    selected: Option<&str>,
    load: impl FnOnce(&str) -> HashSet<String>,
) {
    let session = requests.session;
    requests.observe(user, selected);
    if requests.session != session {
        requests.favorites = user.map(load).unwrap_or_default();
    }
}

pub(super) fn read(user: &str) -> HashSet<String> {
    #[cfg(target_arch = "wasm32")]
    let raw = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(&key(user)).ok().flatten());
    #[cfg(not(target_arch = "wasm32"))]
    let raw = {
        let _ = user;
        None::<String>
    };
    decode(raw.as_deref())
}

pub(super) fn store(user: &str, favorites: &HashSet<String>) {
    #[cfg(target_arch = "wasm32")]
    if let Some(storage) =
        web_sys::window().and_then(|window| window.local_storage().ok().flatten())
    {
        let _ = storage.set_item(&key(user), &encode(favorites));
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (user, favorites);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hydration_is_atomic_with_each_new_session_but_never_overwrites_current_toggles() {
        let mut requests = super::super::state::Requests::default();
        observe_with(&mut requests, Some("alice"), Some("a"), |user| {
            assert_eq!(user, "alice");
            HashSet::from(["saved".into()])
        });
        assert!(requests.favorites.contains("saved"));
        requests.favorites.insert("new-toggle".into());
        observe_with(&mut requests, Some("alice"), Some("b"), |_| {
            panic!("selection change must not reload favorites")
        });
        assert!(requests.favorites.contains("new-toggle"));
        observe_with(&mut requests, None, None, |_| panic!("signed out"));
        assert!(requests.favorites.is_empty());
        observe_with(&mut requests, Some("bob"), Some("a"), |_| {
            HashSet::from(["bob-only".into()])
        });
        assert_eq!(requests.favorites, HashSet::from(["bob-only".into()]));
    }

    #[test]
    fn favorite_and_unfavorite_round_trip_exact_ids() {
        let mut favorites = HashSet::from(["agent-b".into(), "agent-a".into()]);
        assert_eq!(encode(&favorites), r#"["agent-a","agent-b"]"#);
        assert_eq!(decode(Some(&encode(&favorites))), favorites);
        favorites.remove("agent-a");
        assert_eq!(
            decode(Some(&encode(&favorites))),
            HashSet::from(["agent-b".into()])
        );
        favorites.clear();
        assert_eq!(encode(&favorites), "[]");
        assert!(decode(Some(&encode(&favorites))).is_empty());
    }

    #[test]
    fn storage_is_user_scoped_and_malformed_data_never_changes_identity() {
        assert_ne!(key("alice"), key("bob"));
        assert_eq!(key("alice"), "saturn_ui_favorites:alice");
        saturn_app_client::canvas::with_prefix("/c/x", || {
            assert_eq!(key("alice"), "saturn_ui_favorites:alice@x");
        });
        for raw in [None, Some(""), Some("{}"), Some("null"), Some("[1]")] {
            assert!(decode(raw).is_empty());
        }
        assert_eq!(
            decode(Some(r#"["same-title-1","same-title-2","same-title-1"]"#)).len(),
            2
        );
    }
}
