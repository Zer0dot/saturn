use super::*;
use dioxus::prelude::*;

fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}
fn agent() -> AgentRow {
    AgentRow {
        avatar_src: None,
        id: "atlas".into(),
        name: "Atlas".into(),
        role: "Research".into(),
        initial: "A".into(),
        shape: AvatarShape::Circle,
        depth: 0,
        status: AgentStatus::Working,
        stale: false,
        favorite: false,
    }
}
#[test]
fn disconnected_status_does_not_claim_paused_blocked_or_finished() {
    let html = render(|| rsx! { AgentStatusView { status: AgentStatus::Working, stale: true } });
    assert!(html.contains("Working · stale"));
    for fiction in ["Paused", "Blocked", "Finished"] {
        assert!(!html.contains(fiction));
    }
}
#[test]
fn unsupported_header_actions_are_absent_not_dead_controls() {
    let html = render(|| {
        rsx! { ShellHeader {
            id: "test-header", model: HeaderModel { agent: agent(), capabilities: AgentCapabilities { loadout: true, ..Default::default() }, menu_open: true, busy: false, error: None }, on_intent: |_| {},
        } }
    });
    assert!(html.contains("Loadout"));
    for absent in [
        "Resume",
        "Stop",
        "Duplicate",
        "Delete",
        "Mute",
        "Focus branch",
    ] {
        assert!(!html.contains(absent));
    }
}
#[test]
fn frame_owns_one_composer_slot_and_no_editor_or_goals_navigation() {
    let html = render(|| {
        rsx! { ShellFrame {
            id: "frame", navigation: NavigationModel::default(), sidebar: SidebarState::default(), phase: StartPhase::Start,
            conversation: rsx! { "Conversation slot" }, composer: rsx! { div { id: "real-composer", "Caller composer" } },
            loadout: rsx! { "Caller Loadout" }, on_intent: |_| {},
        } }
    });
    assert_eq!(html.matches("id=\"real-composer\"").count(), 1);
    assert_eq!(html.matches("data-slot=\"composer\"").count(), 1);
    assert!(!html.contains("textarea"));
    assert!(!html.contains("Goals"));
    assert!(html.contains("New chat"));
    assert!(html.contains("Caller Loadout"));
    assert!(!html.contains("inert=\"false\""));
    assert!(!html.contains("class=\"ui-shell-product\" inert"));
}
#[test]
fn restored_header_has_info_and_only_supported_stop_or_error_retry() {
    fn header() -> Element {
        rsx! { ShellHeader {
            id: "canonical-header", drawer_active: true,
            model: HeaderModel {
                agent: AgentRow { status: AgentStatus::Error, ..agent() }, menu_open: true, busy: false, error: None,
                capabilities: AgentCapabilities { loadout: true, ask: true, stop: true, resume: true, duplicate: true, delete: true, retry: true, favorite: true, avatar: true },
            }, on_intent: |_| {},
        } }
    }
    let html = render(header);
    assert!(html.contains("aria-label=\"Open Loadout\""));
    assert!(html.contains("title=\"Agent context\""));
    assert!(html.contains("ⓘ"));
    assert!(html.contains("inert=\"true\""), "{html}");
    assert!(html.contains("aria-hidden=\"true\""));
    assert!(html.contains(">Stop</button>"));
    assert!(html.contains(">Retry</button>"));
    for removed in [
        ">Ask</button>",
        ">Loadout</button>",
        "Agent actions",
        ">Resume</button>",
        "•••",
    ] {
        assert!(!html.contains(removed));
    }
}

#[test]
fn chat_avatar_keeps_its_identity_and_capability_gated_edit_button() {
    fn header_cases() -> Element {
        rsx! {
            for (id, avatar, busy) in [("ready-avatar", true, false), ("busy-avatar", true, true), ("readonly-avatar", false, false)] {
                ShellHeader { id,
                    model: HeaderModel { agent: agent(), capabilities: AgentCapabilities { avatar, ..Default::default() }, menu_open: false, busy, error: None },
                    on_intent: |_| {},
                }
            }
        }
    }
    let html = render(header_cases);
    let headers: Vec<_> = html.split("</header>").take(3).collect();
    assert_eq!(headers.len(), 3);
    for header in &headers {
        assert!(header.contains("ui-shell-header-avatar"));
        assert!(header.contains("role=\"group\""));
        assert!(header.contains("title=\""));
        assert!(!header.contains("Agent actions"));
    }
    for header in &headers[..2] {
        assert_eq!(header.matches("aria-label=\"Edit avatar\"").count(), 1);
        assert!(header.contains("ui-shell-header-avatar-edit"));
        assert!(header.contains("fill=\"currentColor\""));
        assert_eq!(header.matches("<button").count(), 1);
    }
    assert!(!headers[0].contains("disabled"));
    assert!(headers[1].contains("disabled"));
    assert!(!headers[2].contains("aria-label=\"Edit avatar\""));
    assert_eq!(headers[2].matches("<button").count(), 0);
}

#[test]
fn chat_header_names_the_agent_beside_its_avatar() {
    let html = render(|| {
        rsx! { ShellHeader {
            id: "named", model: HeaderModel { agent: agent(), menu_open: false, busy: false, error: None,
                capabilities: AgentCapabilities { avatar: true, ..Default::default() } }, on_intent: |_| {},
        } }
    });
    let identity = html
        .split("class=\"ui-shell-header-identity\"")
        .nth(1)
        .and_then(|rest| rest.split("ui-shell-header-actions").next())
        .expect("header identity group");
    let avatar = identity.find("ui-shell-header-avatar\"").expect("avatar");
    let name = identity
        .find("<h2 class=\"ui-shell-header-name\" title=\"Atlas\">Atlas</h2>")
        .expect("name");
    assert!(avatar < name);
}

#[test]
fn inactive_info_is_not_inert_and_is_in_the_tab_order() {
    let html = render(|| {
        rsx! { ShellHeader {
            id:"inactive-info", model:HeaderModel { agent:agent(), menu_open:false, busy:false, error:None,
                capabilities:AgentCapabilities { loadout:true, ..Default::default() } }, on_intent: |_| {},
        } }
    });
    assert!(html.contains("tabindex=\"0\""));
    assert!(html.contains("aria-hidden=\"false\""));
    assert!(!html.contains(" inert="), "{html}");
}

#[test]
fn context_menu_uses_its_target_capabilities_not_the_selected_header_or_mock_actions() {
    fn menu() -> Element {
        rsx! { navigation::AgentContextMenu { id:"target-context", model:AgentMenuModel { x:20., y:80., header: HeaderModel {
            agent: agent(), menu_open:false, busy:false, error:None,
            capabilities:AgentCapabilities { ask:true, loadout:true, favorite:true, duplicate:true, avatar:true, delete:true, ..Default::default() }
        } }, on_intent: |_| {} } }
    }
    let html = render(menu);
    assert!(html.contains("role=\"menu\""));
    for action in [
        "Open conversation",
        "Loadout",
        "Ask agent",
        "Favorite",
        "Duplicate",
        "Edit avatar",
        "Terminate",
    ] {
        assert!(html.contains(action));
    }
    for fiction in [
        ">Resume</button>",
        ">Stop</button>",
        ">Retry</button>",
        "Focus branch",
        "Mute",
    ] {
        assert!(!html.contains(fiction));
    }
    assert_eq!(html.matches("role=\"menuitem\"").count(), 7);
}

#[test]
fn drawer_is_an_always_mounted_edge_panel_with_one_scrolling_configuration_slot() {
    fn frame() -> Element {
        rsx! { ShellFrame {
            id: "drawer-frame", navigation: NavigationModel::default(), sidebar: SidebarState::default(), phase: StartPhase::Chat,
            header: Some(HeaderModel { agent: agent(), capabilities: AgentCapabilities { loadout: true, ..Default::default() }, menu_open: false, busy: false, error: None }),
            conversation: rsx! {}, composer: rsx! {}, loadout: rsx! { input { value: "kept per-agent draft" } }, on_intent: |_| {},
        } }
    }
    let html = render(frame);
    let drawer = html
        .split("id=\"drawer-frame-loadout\"")
        .nth(1)
        .unwrap()
        .split("</aside>")
        .next()
        .unwrap();
    assert!(drawer.contains("data-open=\"false\""));
    assert!(drawer.contains("aria-hidden=\"true\""));
    assert!(drawer.contains("inert=\"true\""));
    assert!(!drawer.contains(" hidden=\""));
    assert_eq!(drawer.matches("ui-shell-loadout-scroll").count(), 1);
    assert!(drawer.contains("ui-shell-loadout-inner"));
    assert!(drawer.contains("aria-label=\"Resize Loadout\""));
    assert!(drawer.contains("aria-valuemin=\"340\""));
    assert!(drawer.contains("aria-valuemax=\"620\""));
    assert!(drawer.contains("aria-valuenow=\"410\""));
    assert!(drawer.contains("aria-label=\"Close Loadout\""));
    assert!(drawer.contains("kept per-agent draft"));
    assert!(!drawer.contains("role=\"tablist\""));
}

#[test]
fn sidebar_starts_at_280_without_changing_compact_or_resize_limits() {
    let sidebar = SidebarState::default();
    assert_eq!(sidebar.expanded_width, 280.);
    assert_eq!(sidebar.width(), 280.);
    assert!(!sidebar.collapsed);
    assert_eq!(
        SidebarState {
            collapsed: true,
            ..sidebar
        }
        .width(),
        46.
    );
    assert_eq!(
        SidebarState {
            collapsed: false,
            ..sidebar
        }
        .width(),
        280.
    );
    assert_eq!(sidebar.dragged(208.).width(), 260.);
    assert_eq!(sidebar.dragged(600.).width(), 480.);
}

fn counted_navigation(needs_open: bool, request_counts: &[usize]) -> Element {
    let needs_you = request_counts
        .iter()
        .enumerate()
        .map(|(index, &pending_requests)| NeedsYouRow {
            agent_id: format!("agent-{index}"),
            agent_name: format!("Agent {index}"),
            pending_requests,
            oldest_request_id: format!("request-{index}"),
            safe_preview: "Choose a layout".into(),
        })
        .collect();
    rsx! { ShellNavigation {
        id: "counted-navigation", sidebar: SidebarState::default(), on_intent: |_| {},
        navigation: NavigationModel {
            agents: vec![agent()], needs_open, swarm_open: true, needs_you,
            ..Default::default()
        },
    } }
}

fn section_heading<'a>(html: &'a str, class: &str) -> &'a str {
    html.split(&format!("class=\"{class}\""))
        .nth(1)
        .unwrap()
        .split("</button>")
        .next()
        .unwrap()
}

#[test]
fn needs_you_keeps_one_shortcut_until_both_requests_and_error_clear() {
    let mut navigation = NavigationModel {
        agents: vec![AgentRow {
            status: AgentStatus::Error,
            ..agent()
        }],
        needs_you: vec![NeedsYouRow {
            agent_id: "atlas".into(),
            agent_name: "Atlas".into(),
            pending_requests: 2,
            oldest_request_id: "first".into(),
            safe_preview: "Pick one".into(),
        }],
        ..Default::default()
    };
    assert!(navigation.needs_you_errors().is_empty());
    navigation.needs_you.clear();
    assert_eq!(navigation.needs_you_errors(), vec![&navigation.agents[0]]);
    for status in [
        AgentStatus::Reconnecting,
        AgentStatus::Working,
        AgentStatus::Idle,
    ] {
        navigation.agents[0].status = status;
        assert!(navigation.needs_you_errors().is_empty());
    }
}

#[test]
fn needs_you_counts_an_error_alongside_pending_requests() {
    let html = render(|| {
        let navigation = NavigationModel {
            agents: vec![AgentRow {
                status: AgentStatus::Error,
                ..agent()
            }],
            needs_open: false,
            needs_you: vec![NeedsYouRow {
                agent_id: "other".into(),
                agent_name: "Other".into(),
                pending_requests: 2,
                oldest_request_id: "first".into(),
                safe_preview: "Pick one".into(),
            }],
            ..Default::default()
        };
        rsx! { ShellNavigation { id: "errors", navigation, sidebar: SidebarState::default(), on_intent: |_| {} } }
    });
    let heading = section_heading(&html, "ui-shell-needs");
    assert!(heading.contains("Needs you · 2 requests · 1 error"));
    assert!(heading.contains("class=\"ui-shell-count\">3</span>"));
    assert_eq!(html.matches("ui-shell-request-row").count(), 2);
    assert!(html.contains("aria-label=\"Atlas · Error\""));
}

#[test]
fn needs_you_resolves_avatars_by_id_even_with_duplicate_names() {
    let html = render(|| {
        let needs_you = ["atlas", "unknown", "other"]
            .into_iter()
            .map(|id| NeedsYouRow {
                agent_id: id.into(),
                agent_name: "Atlas".into(),
                pending_requests: 1,
                oldest_request_id: format!("request-{id}"),
                safe_preview: "Choose a layout".into(),
            })
            .collect();
        let agents = vec![
            AgentRow {
                id: "other".into(),
                ..agent()
            },
            AgentRow {
                favorite: true,
                avatar_src: Some("/api/v1/files/frog.png".into()),
                ..agent()
            },
        ];
        rsx! { ShellNavigation {
            id: "requests", sidebar: SidebarState::default(), on_intent: |_| {},
            navigation: NavigationModel { agents, needs_you, needs_open: true, favorites_open: true, ..Default::default() },
        } }
    });
    let mut requests = html
        .split("class=\"ui-shell-request-row\"")
        .skip(1)
        .map(|row| row.split_once("</button>").unwrap().0);
    assert!(requests.next().unwrap().contains("/api/v1/files/frog.png"));
    for _ in 0..2 {
        let fallback = requests.next().unwrap();
        assert!(fallback.contains("ui-shell-avatar-glyph\">A</span>"));
        assert!(!fallback.contains("<img"));
    }
}

#[test]
fn heading_badges_omit_agents_and_only_summarize_collapsed_needs_you() {
    let expanded = render(|| counted_navigation(true, &[2, 1]));
    let collapsed = render(|| counted_navigation(false, &[2, 1]));
    for html in [&expanded, &collapsed] {
        assert!(!section_heading(html, "ui-shell-swarm").contains("ui-shell-count"));
        assert!(html.contains("Needs you · 3 requests"));
        assert!(html.contains("class=\"ui-shell-count\">2</span>"));
        assert!(html.contains("class=\"ui-shell-count\">1</span>"));
    }
    assert!(!section_heading(&expanded, "ui-shell-needs").contains("ui-shell-count"));
    assert!(
        section_heading(&collapsed, "ui-shell-needs").contains("class=\"ui-shell-count\">3</span>")
    );
}

#[test]
fn needs_you_heading_omits_zero_for_empty_and_zero_request_rows() {
    for html in [
        render(|| counted_navigation(false, &[])),
        render(|| counted_navigation(true, &[])),
        render(|| counted_navigation(false, &[0])),
        render(|| counted_navigation(true, &[0])),
    ] {
        let heading = section_heading(&html, "ui-shell-needs");
        assert!(heading.contains("Needs you · 0 requests"));
        assert!(heading.contains("Needs you</span>"));
        assert!(!heading.contains("ui-shell-count"));
        assert!(!section_heading(&html, "ui-shell-swarm").contains("ui-shell-count"));
        assert!(!html.contains("ui-shell-request-row"));
    }
}

#[test]
fn favorites_follow_needs_with_plain_count_and_separate_shortcut_content() {
    let html = render(|| {
        let mut atlas = agent();
        atlas.favorite = true;
        let sable = AgentRow {
            avatar_src: None,
            id: "sable".into(),
            name: "Sable".into(),
            depth: 1,
            ..agent()
        };
        let iris = AgentRow {
            avatar_src: None,
            id: "iris".into(),
            name: "Iris".into(),
            role: "Builder".into(),
            depth: 2,
            favorite: true,
            ..agent()
        };
        rsx! { ShellNavigation {
            id: "favorite-navigation", sidebar: SidebarState::default(), on_intent: |_| {},
            navigation: NavigationModel { agents: vec![atlas, sable, iris], selected_agent: Some("atlas".into()), ..Default::default() },
        } }
    });
    let needs = html.find("class=\"ui-shell-needs\"").unwrap();
    let favorites = html.find("class=\"ui-shell-favorites\"").unwrap();
    let swarm = html.find("class=\"ui-shell-swarm\"").unwrap();
    assert!(needs < favorites && favorites < swarm);
    let shortcuts = &html[favorites..swarm];
    assert!(shortcuts.contains("class=\"ui-shell-favorites-count\">2</span>"));
    assert_eq!(
        shortcuts.matches("class=\"ui-shell-favorite-row").count(),
        2
    );
    assert_eq!(
        shortcuts
            .matches("class=\"ui-shell-favorite-star\"")
            .count(),
        2
    );
    assert_eq!(shortcuts.matches("ui-shell-favorite-role").count(), 2);
    for role in ["Research", "Builder"] {
        assert!(shortcuts.contains(&format!("class=\"ui-shell-agent-name-copy\">{role}</span>")));
    }
    assert!(!shortcuts.contains("ui-shell-agent-text"));
    assert!(!shortcuts.contains("ui-shell-depth-"));
    assert!(html.contains("Atlas descendants · 2 agents"));
    assert!(html.contains("Sable descendants · 1 agent"));
    assert!(!html.contains("1 agents"));
    // The same truthful singular label also appears as visible disclosure text.
    assert_eq!(html.matches("1 agent").count(), 2);
}

fn collapsible_favorites_navigation(open: bool) -> Element {
    let mut favorite = agent();
    favorite.favorite = true;
    rsx! { ShellNavigation {
        id: "collapsible-navigation", sidebar: SidebarState::default(), on_intent: |_| {},
        navigation: NavigationModel { agents: vec![favorite], favorites_open: open, ..Default::default() },
    } }
}

#[test]
fn favorites_disclosure_is_controlled_and_keeps_hidden_shortcuts_mounted() {
    let open = render(|| collapsible_favorites_navigation(true));
    let closed = render(|| collapsible_favorites_navigation(false));
    for (html, expanded) in [(&open, "true"), (&closed, "false")] {
        let section = html.split("class=\"ui-shell-favorites\"").nth(1).unwrap();
        let heading = section.split("</button>").next().unwrap();
        assert!(heading.contains("<button"));
        assert!(heading.contains("aria-label=\"Favorites · 1 agent\""));
        assert!(heading.contains(&format!("aria-expanded=\"{expanded}\"")));
        assert!(heading.contains("aria-controls=\"collapsible-navigation-favorites\""));
        assert!(heading.contains("class=\"ui-shell-favorites-count\">1</span>"));
        assert_eq!(heading.matches("<button").count(), 1);
        assert_eq!(section.matches("class=\"ui-shell-favorite-row").count(), 1);
        let list = section
            .split("id=\"collapsible-navigation-favorites\"")
            .nth(1)
            .unwrap()
            .split('>')
            .next()
            .unwrap();
        assert_eq!(list.contains("hidden"), expanded == "false");
    }
}

#[test]
fn working_avatar_matches_canonical_two_sided_orbit_and_round_identity() {
    let html = render(|| rsx! { AgentAvatar { agent: agent() } });
    assert!(html.contains("ui-shell-avatar-working"));
    assert_eq!(html.matches("viewBox=\"0 0 72 60\"").count(), 2);
    assert!(html.contains("M-47 0 A47 18 0 0 1 47 0 L37 0 A37 10.5 0 0 0 -37 0 Z"));
    assert!(html.contains("M-47 0 A47 18 0 0 0 47 0 L37 0 A37 10.5 0 0 1 -37 0 Z"));
    assert!(!html.contains("ui-shell-avatar-diamond"));
}

#[cfg(feature = "ui-gallery")]
mod fixture {
    use super::super::preview::*;
    use super::*;
    #[test]
    fn create_failure_keeps_draft_but_failed_send_clears_it_and_is_dismiss_only() {
        let mut state = StartFixture {
            draft: "Actual submitted text".into(),
            ..Default::default()
        };
        state.submit(FirstSendResult::CreateFailure);
        assert_eq!(state.draft, "Actual submitted text");
        assert!(state.created_agent.is_none());
        assert_eq!(state.phase, StartPhase::Start);
        state.submit(FirstSendResult::SendFailure);
        let created = state.created_agent.clone();
        assert_eq!(state.submitted, "Actual submitted text");
        assert!(state.draft.is_empty());
        assert_eq!(state.operation, StartOperation::SendFailed);
        state.submit(FirstSendResult::Success);
        assert_eq!(state.operation, StartOperation::SendFailed);
        assert_eq!(state.submitted, "Actual submitted text");
        assert_eq!(state.created_agent, created);
        assert_eq!(state.creates, 1);
        state.dismiss_failed();
        assert!(state.submitted.is_empty());
        assert_eq!(state.operation, StartOperation::Ready);
        assert_eq!(state.created_agent, created);
        state.draft = "Different message".into();
        state.submit(FirstSendResult::Success);
        assert_eq!(state.submitted, "Different message");
        assert_eq!(state.created_agent, created);
        assert_eq!(state.creates, 1);
    }
    #[test]
    fn explicit_new_chat_after_creation_cannot_reuse_previous_agent() {
        let mut state = StartFixture {
            draft: "First".into(),
            ..Default::default()
        };
        state.submit(FirstSendResult::Success);
        let first = state.created_agent.clone();
        state.enter_new_chat();
        assert!(state.created_agent.is_none());
        assert_eq!(state.phase, StartPhase::Start);
        state.draft = "Second".into();
        state.submit(FirstSendResult::Success);
        assert_ne!(state.created_agent, first);
        assert_eq!(state.creates, 2);
    }
    #[test]
    fn empty_submit_and_navigation_alone_create_nothing() {
        let mut state = StartFixture::default();
        state.submit(FirstSendResult::Success);
        assert!(state.created_agent.is_none());
        assert_eq!(state.creates, 0);
        assert_eq!(fixture_navigation(true).agents.len(), 4);
        assert_eq!(needs_you_total(&fixture_navigation(true).needs_you), 3);
        assert!(fixture_navigation(false).agents.is_empty());
    }
}

#[test]
fn approved_art_keeps_opaque_suffixes_and_full_source_animation() {
    // CLI 0.7.9's extension dispatch is case-sensitive. Lowercase these and the
    // image optimizer re-encodes this 120-frame source as a single still image.
    let motion = APPROVED_PLANET_MOTION.bundled();
    let still = APPROVED_PLANET_STILL.bundled();
    assert_eq!(
        std::path::Path::new(motion.absolute_source_path()).extension(),
        Some(std::ffi::OsStr::new("WEBP"))
    );
    assert_eq!(
        std::path::Path::new(still.absolute_source_path()).extension(),
        Some(std::ffi::OsStr::new("PNG"))
    );
    let png = include_bytes!("art/planet.PNG");
    assert_eq!(png.len(), 155_549);
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");

    let webp = include_bytes!("art/planet-motion.WEBP");
    assert_eq!(webp.len(), 3_901_468);
    assert_eq!(&webp[..4], b"RIFF");
    assert_eq!(&webp[8..12], b"WEBP");
    assert_eq!(
        u32::from_le_bytes(webp[4..8].try_into().unwrap()) as usize + 8,
        webp.len()
    );
    // Parse top-level chunks rather than counting marker bytes inside pixels.
    let mut offset = 12;
    let mut frames = 0;
    let mut duration_ms = 0;
    while offset < webp.len() {
        assert!(offset + 8 <= webp.len());
        let length = u32::from_le_bytes(webp[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let payload = offset + 8;
        assert!(payload + length <= webp.len());
        if &webp[offset..offset + 4] == b"ANMF" {
            assert!(length >= 16);
            let duration = u32::from_le_bytes([
                webp[payload + 12],
                webp[payload + 13],
                webp[payload + 14],
                0,
            ]);
            assert_eq!(duration, 300);
            duration_ms += duration;
            frames += 1;
        }
        offset = payload + length + (length & 1);
    }
    assert_eq!(offset, webp.len());
    assert_eq!(frames, 120);
    assert_eq!(duration_ms, 36_000);
}

#[test]
fn shortcut_hint_visibility_is_controlled_not_only_persisted() {
    fn hidden() -> Element {
        rsx! { ShellFrame {
            id:"hint-shell", navigation:NavigationModel::default(), header:None,
            phase:StartPhase::Start, on_intent: |_| {},
            sidebar:SidebarState::default(), show_hotkey_hints:false,
            conversation:rsx!{}, composer:rsx!{}, loadout:rsx!{}
        } }
    }
    let html = render(hidden);
    assert!(!html.contains("<kbd"), "{html}");
}

#[test]
fn stored_avatar_is_displayed_without_replacing_execution_status_orbit() {
    fn image() -> Element {
        let mut value = agent();
        value.avatar_src = Some("/api/v1/files/stored-avatar.png".into());
        rsx! { AgentAvatar { agent:value } }
    }
    let html = render(image);
    assert!(html.contains("ui-shell-avatar-image"));
    assert!(html.contains("/api/v1/files/stored-avatar.png"));
    assert!(html.contains("ui-shell-orbit-front"));
    assert!(html.contains("ui-shell-orbit-back"));
}

#[test]
fn sidebar_management_moves_to_settings_while_per_agent_actions_keep_capabilities() {
    fn management() -> Element {
        rsx! {
            ShellNavigation { id:"managed-navigation", sidebar:SidebarState::default(),
                navigation:NavigationModel { can_manage_agents:true, ..Default::default() }, on_intent: |_| {} }
            navigation::AgentContextMenu { id:"managed-context", model:AgentMenuModel { x:20.,y:80., header:HeaderModel { agent:agent(), menu_open:true,busy:false,error:None,
                capabilities:AgentCapabilities {avatar:true,delete:true,..Default::default()} } }, on_intent: |_| {} }
        }
    }
    let html = render(management);
    assert!(!html.contains("Manage agents"));
    assert!(!html.contains("aria-label=\"Files\""));
    assert!(html.contains("Open Settings"));
    assert!(html.contains("Edit avatar"));
    assert!(html.contains("Terminate"));
}
#[test]
fn agent_pick_closes_compact_overlay_without_a_width_transition() {
    // Only an agent pick snaps shut; explicit and other navigation closes animate.
    assert!(ShellIntent::SelectAgent("atlas".into()).closes_compact_navigation_instantly());
    for animated in [
        ShellIntent::ToggleSidebar,
        ShellIntent::NewChat,
        ShellIntent::Settings,
        ShellIntent::ManageAgents,
    ] {
        assert!(!animated.closes_compact_navigation_instantly());
    }
    assert_eq!(nav_close_mode(true, true), "instant");
    assert_eq!(nav_close_mode(true, false), "animated");
    assert_eq!(nav_close_mode(false, true), "animated");
    let html = render(|| {
        rsx! { ShellFrame {
            id: "frame", navigation: NavigationModel::default(), sidebar: SidebarState::default(), phase: StartPhase::Start,
            conversation: rsx! { "c" }, composer: rsx! { "x" }, loadout: rsx! { "l" }, on_intent: |_| {},
        } }
    });
    assert!(html.contains("data-nav-close=\"animated\""));
}

#[test]
fn switch_fallback_veil_is_opaque_at_full_cover_and_keeps_the_prefixed_test() {
    let css = include_str!("../../../assets/ui-shell.css");
    let start = css
        .find("@supports not (backdrop-filter: blur(1px)) { @supports not (-webkit-backdrop-filter: blur(1px)) {")
        .expect("nested fallback: prefixed-only browsers keep the glass");
    let block = &css[start..start + css[start..].find("} }").expect("fallback end")];
    assert!(
        block.contains(".ui-switch-glass { background: rgba(10,11,12,var(--ui-switch-level,0));"),
        "veil alpha = level, opaque at cover: {block}"
    );
    // lightningcss folds `not ((a) or (-webkit-a))` to `not (a)`; never use it.
    assert!(!css.contains("or (-webkit-backdrop-filter"));
}

/// For every tone: idle and armed lay out the same two overlaid labels
/// (only their opacity changes), so arming never changes the width. The
/// default tone stays Danger.
#[test]
fn inline_confirm_reserves_both_labels_in_every_tone() {
    use crate::ui::ButtonTone;
    thread_local!(static TONE: std::cell::Cell<Option<ButtonTone>> = const { std::cell::Cell::new(None) });
    for (tone, class) in [
        (None, "ui-button ui-button-danger ui-inline-confirm"),
        (
            Some(ButtonTone::Danger),
            "ui-button ui-button-danger ui-inline-confirm",
        ),
        (
            Some(ButtonTone::Primary),
            "ui-button ui-button-primary ui-inline-confirm",
        ),
        (Some(ButtonTone::Quiet), "ui-button ui-inline-confirm"),
    ] {
        TONE.with(|cell| cell.set(tone));
        let html = render(|| match TONE.with(|cell| cell.get()) {
            None => {
                rsx! { DelayedConfirmButton { identity: "x", label: "Apply", on_confirm: |_| {} } }
            }
            Some(tone) => {
                rsx! { DelayedConfirmButton { identity: "x", label: "Apply", tone, on_confirm: |_| {} } }
            }
        });
        assert!(html.contains(&format!("class=\"{class}\"")), "{html}");
        let label = html
            .split("class=\"ui-inline-confirm-label\"")
            .nth(1)
            .expect("overlaid labels");
        assert!(label.contains("opacity:1\">Apply</span>"), "{label}");
        assert!(label.contains("opacity:0\">Confirm</span>"), "{label}");
    }
    // No tone gets a rule that sizes an inline confirm differently.
    let css = include_str!("../../../assets/ui-shell.css");
    for rule in css
        .split('}')
        .filter(|rule| rule.contains("ui-inline-confirm"))
    {
        if rule.contains("ui-button-primary") || rule.contains("data-danger") {
            assert!(
                !["width", "padding", "font", "letter-spacing"]
                    .iter()
                    .any(|property| rule.contains(property)),
                "{rule}"
            );
        }
    }
}
