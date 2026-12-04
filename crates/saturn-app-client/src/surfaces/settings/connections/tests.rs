use super::*;
fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}
#[test]
fn configured_deployment_search_key_is_not_removable_or_called_verified() {
    let html = render(|| {
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true,
            search: vec![SearchProviderView { id: "tavily".into(), configured: true, removable: false, ..Default::default() }], ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert!(html.contains("Deployment-supplied key configured; cannot remove here"));
    assert!(!html.contains("Remove stored search key…"));
    assert!(html.contains("type=\"password\""));
    assert!(!html.contains("value=\"off\""));
    assert!(!html.contains("Fallback"));
}
#[test]
fn invalid_organization_cannot_navigate_and_valid_setup_preserves_current_tab_drafts() {
    let invalid = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { can_setup: true, org: "invalid/name".into(), can: every_github_change(), ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(!invalid.contains("href=\"/api/v1/auth/github/app/new"));
    let valid = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { can_setup: true, org: "synthetic-org".into(), can: every_github_change(), ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    assert!(valid.contains("href=\"/api/v1/auth/github/app/new?owner=synthetic-org\""));
    assert!(valid.contains("target=\"_blank\""));
    assert!(valid.contains("noopener noreferrer"));
}
#[test]
fn an_empty_selection_cannot_be_applied() {
    let html = render_github(|| GithubView {
        repositories: vec![RepositoryView {
            id: 1,
            label: "synthetic/one".into(),
            selected: false,
        }],
        can: every_github_change(),
        ..unmanaged_github()
    });
    assert!(disabled(&html, "Apply repositories"));
    assert!(!disabled(&html, "Discard repository changes"));
}
#[test]
fn host_grant_shows_actual_scope_and_revoke_is_agent_local() {
    let html = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, hosts: vec![HostGrantView { target: "host:a:3:nas".into(), agent_id: "a".into(), agent_label: "Synthetic agent".into(), host: "nas".into(), addresses: vec!["192.168.1.2".into()], granted: "Synthetic date".into(), ..Default::default() }], ..Default::default() }, on_intent: |_| {}, initial: "host:host:a:3:nas".to_string() } },
    );
    assert!(html.contains("192.168.1.2"));
    assert!(html.contains("Synthetic agent"));
    assert!(html.contains("other agents are unchanged"));
    assert!(html.contains("Revoke agent") && html.contains("host access…"));
}
#[test]
fn connections_are_one_list_row_each_and_first_row_is_inspected() {
    let html = render(|| {
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true,
            search: vec![SearchProviderView { id: "tavily".into(), configured: true, removable: true, ..Default::default() },
                SearchProviderView { id: "exa".into(), ..Default::default() }],
            selected_search: Some("tavily".into()),
            hosts: vec![HostGrantView { target: "host:a:3:nas".into(), host: "nas".into(), agent_label: "Synthetic agent".into(), ..Default::default() }],
            ..Default::default()
        }, on_intent: |_| {} } }
    });
    assert_eq!(
        html.matches("class=\"settings-split-row\"").count(),
        5,
        "tavily, exa, GitHub, host, mcp placeholder"
    );
    assert!(html.contains("Web search · Stored key · Active"));
    assert!(html.contains("Web search · Not configured"));
    // First row auto-selected: only its inspector is shown.
    assert_eq!(html.matches("aria-selected=\"true\"").count(), 1);
    assert!(
        html.contains("id=\"settings-connections-list-row-search:tavily\" aria-selected=\"true\"")
            || html.contains(
                "aria-selected=\"true\" id=\"settings-connections-list-row-search:tavily\""
            )
    );
    assert!(html.contains("Remove stored search key…"));
    assert!(!html.contains("Validate and apply PAT"));
    assert!(html.contains("Refresh connections"));
    assert!(html.contains("Search connections"));
}
#[test]
fn github_inspector_keeps_every_github_control() {
    let html = render(
        || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { configured: true, connected: true, can_disconnect: true, can_forget: true, pool_loaded: true, ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
    );
    for label in [
        "Repository access",
        "Apply repositories",
        "Discard repository changes",
        "Active GitHub source",
        "More GitHub actions",
        "Remove stored PAT",
        "Validate and apply PAT",
        "Discard PAT",
    ] {
        assert!(html.contains(&format!("aria-label=\"{label}\"")), "{label}");
    }
    assert!(
        html.contains("No active grants"),
        "empty hosts still listed"
    );
}
/// Off the default canvas the server reports `install: false` for everyone
/// (installing is default-only); the connector still gets the link there
/// through `install_default`.
#[test]
fn github_connect_links_are_offered_only_on_the_default_canvas() {
    let html = crate::canvas::with_prefix("/c/abc", || {
        render(
            || rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github: GithubView { can_setup: true, can_install: true, org: "synthetic-org".into(), can: every_change_off_default(), ..Default::default() }, ..Default::default() }, on_intent: |_| {} } },
        )
    });
    assert!(!html.contains("/auth/github/"));
    let link = html
        .split("href=\"/?config=connections\"")
        .nth(1)
        .expect("default canvas link");
    assert!(link.starts_with(">Connect or change GitHub globally ↗</a>"));
    assert!(html.contains("<a class=\"ui-button\" href=\"/?config=connections\""));
}
/// The opening tag of the control named `name`.
fn control<'a>(html: &'a str, name: &str) -> &'a str {
    let at = html
        .find(&format!("aria-label=\"{name}\""))
        .unwrap_or_else(|| panic!("no {name} control"));
    let start = html[..at].rfind('<').unwrap();
    let end = at + html[at..].find('>').unwrap();
    &html[start..end]
}
/// The control named `name` is disabled.
fn disabled(html: &str, name: &str) -> bool {
    control(html, name).contains("disabled=true")
}
/// Every `<input>` of `kind` (and named `group`, if given).
fn inputs<'a>(html: &'a str, kind: &str, group: Option<&str>) -> Vec<&'a str> {
    html.split("<input")
        .skip(1)
        .map(|tag| tag.split('>').next().unwrap())
        .filter(|tag| tag.contains(&format!("type=\"{kind}\"")))
        .filter(|tag| group.is_none_or(|group| tag.contains(&format!("name=\"{group}\""))))
        .collect()
}
fn unmanaged_github() -> GithubView {
    GithubView {
        configured: true,
        connected: true,
        can_install: true,
        can_disconnect: true,
        can_forget: true,
        pool_loaded: true,
        pool_mode: PoolMode::Selected,
        pat: "draft".into(),
        installations: vec![InstallationView {
            id: 1,
            label: "synthetic".into(),
            suspended: false,
        }],
        repositories: vec![RepositoryView {
            id: 1,
            label: "synthetic/one".into(),
            selected: true,
        }],
        pool_status: FormStatus {
            dirty: true,
            ..Default::default()
        },
        pat_form: FormStatus {
            dirty: true,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn render_github(github: fn() -> GithubView) -> String {
    thread_local!(static VIEW: std::cell::Cell<Option<fn() -> GithubView>> = const { std::cell::Cell::new(None) });
    VIEW.with(|view| view.set(Some(github)));
    render(|| {
        let github = VIEW.with(|view| view.get().unwrap())();
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true, github, ..Default::default() }, on_intent: |_| {}, initial: "github".to_string() } }
    })
}
/// Every control that changes the GitHub setup, by accessible name.
const GITHUB_CHANGES: [&str; 7] = [
    "Apply repositories",
    "Discard repository changes",
    "Use installation synthetic",
    "More GitHub actions",
    "Install / reconnect GitHub App",
    "Remove stored PAT",
    "Validate and apply PAT",
];
#[test]
fn every_pool_control_is_disabled_for_whoever_did_not_connect_it() {
    let html = render_github(|| GithubView {
        can: GithubCan {
            pool_edit: false,
            ..every_github_change()
        },
        ..unmanaged_github()
    });
    assert!(disabled(&html, "Apply repositories"));
    assert!(disabled(&html, "Discard repository changes"));
    let modes = inputs(&html, "radio", Some("github-pool-mode"));
    assert_eq!(modes.len(), 3);
    let checkboxes = inputs(&html, "checkbox", None);
    assert!(!checkboxes.is_empty());
    for tag in modes.into_iter().chain(checkboxes) {
        assert!(tag.contains("disabled=true"), "{tag}");
    }
    assert_eq!(repo_rows_locked(&html), [true]);
}
/// Whether each repository row is rendered locked (dimmed as disabled).
fn repo_rows_locked(html: &str) -> Vec<bool> {
    html.split("<label class=\"provider-discovered\"")
        .skip(1)
        .map(|tag| {
            tag.split('>')
                .next()
                .unwrap()
                .contains("data-locked=\"true\"")
        })
        .collect()
}
#[test]
fn repository_rows_dim_unless_editable_and_apply_waits_for_a_draft() {
    fn saved(mode: PoolMode) -> GithubView {
        GithubView {
            pool_mode: mode,
            can: every_github_change(),
            pool_status: FormStatus::default(),
            ..unmanaged_github()
        }
    }
    let selected = render_github(|| saved(PoolMode::Selected));
    assert_eq!(repo_rows_locked(&selected), [false]);
    assert!(disabled(&selected, "Apply repositories"));
    assert!(disabled(&selected, "Discard repository changes"));
    for html in [
        render_github(|| saved(PoolMode::All)),
        render_github(|| saved(PoolMode::None)),
    ] {
        assert_eq!(repo_rows_locked(&html), [true]);
        assert!(disabled(&html, "Apply repositories"));
        assert!(disabled(&html, "Discard repository changes"));
    }
}
#[test]
fn github_controls_are_disabled_for_whoever_did_not_connect_them() {
    for canvas in ["", "/c/abc"] {
        let html = crate::canvas::with_prefix(canvas, || render_github(unmanaged_github));
        // Off the default canvas the install slot holds the global link and
        // the PAT section has no controls.
        let elsewhere = [
            "Install / reconnect GitHub App",
            "Remove stored PAT",
            "Validate and apply PAT",
        ];
        for label in GITHUB_CHANGES {
            if canvas.is_empty() || !elsewhere.contains(&label) {
                assert!(disabled(&html, label), "{canvas} {label}");
            }
        }
        for tag in inputs(&html, "radio", None) {
            assert!(tag.contains("disabled=true"), "{canvas} {tag}");
        }
        // PatMode and PatSave denied: the App | PAT source, the token field
        // and its apply.
        let sources = inputs(&html, "radio", Some("github-source"));
        assert_eq!(sources.len(), 2);
        assert!(sources.iter().all(|tag| tag.contains("disabled=true")));
        if canvas.is_empty() {
            assert!(inputs(&html, "password", None)[0].contains("disabled=true"));
            assert_eq!(html.matches("id=\"github-pat\"").count(), 1);
            assert!(disabled(&html, "Validate and apply PAT"));
        }
        assert!(!html.contains("/auth/github/start"));
        assert!(!html.contains("config=connections"));
    }

    let html = render_github(|| GithubView {
        can: every_github_change(),
        ..unmanaged_github()
    });
    for label in GITHUB_CHANGES {
        if label != "Install / reconnect GitHub App" {
            assert!(!disabled(&html, label), "{label}");
        }
    }
    assert!(html.contains("href=\"/api/v1/auth/github/start\""));
    assert!(!control(&html, "Install / reconnect GitHub App").contains("disabled"));
}
#[test]
fn connecting_github_is_disabled_for_whoever_may_not_install() {
    let setup = render_github(|| GithubView {
        can_setup: true,
        ..Default::default()
    });
    assert!(disabled(&setup, "Set up GitHub App (opens GitHub)"));
    assert!(!setup.contains("/auth/github/app/new"));
    let elsewhere = crate::canvas::with_prefix("/c/abc", || render_github(unmanaged_github));
    assert!(elsewhere.contains(">Connect or change GitHub globally ↗</button>"));
    assert!(!elsewhere.contains("config=connections"));
}
/// Off the default canvas `install` is false for everyone; the link to the
/// default canvas follows whether the viewer may install there.
#[test]
fn the_global_link_follows_installing_on_the_default_canvas() {
    let link = |install_default: bool| {
        let view = if install_default {
            || GithubView {
                can: every_change_off_default(),
                ..unmanaged_github()
            }
        } else {
            || GithubView {
                can: GithubCan {
                    install_default: false,
                    ..every_change_off_default()
                },
                ..unmanaged_github()
            }
        };
        crate::canvas::with_prefix("/c/abc", || render_github(view))
    };
    let connector = link(true);
    assert!(connector.contains("<a class=\"ui-button\" href=\"/?config=connections\">Connect or change GitHub globally ↗</a>"));
    let member = link(false);
    let at = member
        .find(">Connect or change GitHub globally ↗</button>")
        .expect("disabled global link");
    let button = &member[member[..at].rfind("<button").unwrap()..at];
    assert!(button.contains("disabled=true"), "{button}");
    assert!(!member.contains("config=connections"));
}
#[test]
fn the_staged_mode_decides_the_repositories_and_how_apply_confirms() {
    let checked = |html: &str| -> Vec<bool> {
        inputs(html, "checkbox", None)
            .iter()
            .map(|tag| tag.contains("checked=true"))
            .collect()
    };
    let all = render_github(|| GithubView {
        pool_mode: PoolMode::All,
        repositories: vec![RepositoryView {
            id: 1,
            label: "synthetic/one".into(),
            selected: false,
        }],
        can: every_github_change(),
        ..unmanaged_github()
    });
    assert_eq!(checked(&all), [true]);
    assert!(inputs(&all, "checkbox", None)[0].contains("disabled=true"));
    let apply = control(&all, "Apply repositories");
    assert!(apply.contains("ui-button-primary") && apply.contains("data-confirm-armed"));
    assert!(!apply.contains("disabled=true"));

    let none = render_github(|| GithubView {
        pool_mode: PoolMode::None,
        can: every_github_change(),
        ..unmanaged_github()
    });
    assert_eq!(checked(&none), [false]);
    let apply = control(&none, "Apply repositories");
    assert!(apply.contains("ui-button-danger") && apply.contains("data-confirm-armed"));

    let selected = render_github(|| GithubView {
        can: every_github_change(),
        ..unmanaged_github()
    });
    assert_eq!(checked(&selected), [true]);
    assert!(!inputs(&selected, "checkbox", None)[0].contains("disabled=true"));
    let apply = control(&selected, "Apply repositories");
    assert!(apply.contains("ui-button-primary") && !apply.contains("data-confirm-armed"));
    let modes = inputs(&selected, "radio", Some("github-pool-mode"));
    assert!(modes[1].contains("checked=true") && !modes[0].contains("checked=true"));
}

fn every_github_change() -> GithubCan {
    GithubCan {
        install: true,
        pool_edit: true,
        select_installation: true,
        disconnect: true,
        forget_app: true,
        pat_save: true,
        pat_remove: true,
        pat_mode: true,
        install_default: true,
    }
}
/// What the server reports off the default canvas to whoever may change
/// everything: the shared setup is changed from the default canvas only.
fn every_change_off_default() -> GithubCan {
    GithubCan {
        pool_edit: true,
        install_default: true,
        ..GithubCan::default()
    }
}
/// Off the default canvas the connector edits the pool and reaches the
/// default canvas through the link; the source, the menu and installation
/// switching are disabled, and the PAT section shows its state only.
#[test]
fn off_the_default_canvas_the_shared_setup_is_read_only() {
    let html = crate::canvas::with_prefix("/c/abc", || {
        render_github(|| GithubView {
            pat_status: "Stored as octocat".into(),
            can: every_change_off_default(),
            ..unmanaged_github()
        })
    });
    assert!(!disabled(&html, "Apply repositories"));
    for label in ["More GitHub actions", "Use installation synthetic"] {
        assert!(disabled(&html, label), "{label}");
    }
    let sources = inputs(&html, "radio", Some("github-source"));
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|tag| tag.contains("disabled=true")));
    assert!(html.contains("<a class=\"ui-button\" href=\"/?config=connections\">"));
    let token = html.split("id=\"github-token\"").nth(1).unwrap();
    assert!(token.contains("Stored as octocat"));
    for absent in [
        "<input",
        "Remove stored PAT",
        "Validate and apply PAT",
        "Discard PAT",
    ] {
        assert!(!token.contains(absent), "{absent}");
    }

    let home = render_github(|| GithubView {
        can: every_github_change(),
        ..unmanaged_github()
    });
    let token = home.split("id=\"github-token\"").nth(1).unwrap();
    assert!(token.contains("<input") && token.contains("Validate and apply PAT"));
}
#[test]
fn github_card_is_repositories_connection_then_token_without_help_copy() {
    let html = render_github(|| GithubView {
        can: every_github_change(),
        ..unmanaged_github()
    });
    let card = html.split("id=\"settings-github\"").nth(1).unwrap();
    let sections: Vec<_> = ["github-repositories", "github-connection", "github-token"]
        .iter()
        .map(|id| card.find(&format!("id=\"{id}\"")).unwrap())
        .collect();
    assert!(sections.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(!card.contains("settings-help"));
    assert!(!card.contains("<h3"));
    for retired in [
        "Refresh GitHub status",
        "Load installed repositories",
        "Use all installed",
        "Use no repositories",
    ] {
        assert!(!card.contains(retired), "{retired}");
    }
}
#[test]
fn repositories_appear_once_connected_and_the_menu_only_with_something_in_it() {
    let html = render_github(|| GithubView {
        can_setup: true,
        can: every_github_change(),
        ..Default::default()
    });
    assert!(!html.contains("github-repositories"));
    assert!(!html.contains("More GitHub actions"));
    let failed = render_github(|| GithubView {
        pool_loaded: false,
        pool_error: Some("Could not load installed repositories.".into()),
        can: every_github_change(),
        ..unmanaged_github()
    });
    assert!(!disabled(&failed, "Retry loading repositories"));
}
/// The connection status has a line of its own and the actions a row of
/// their own on every canvas and role, so nothing moves with the status's
/// length.
#[test]
fn connection_status_and_actions_have_fixed_rows() {
    for canvas in ["", "/c/abc"] {
        for can in [
            every_github_change(),
            every_change_off_default(),
            GithubCan::default(),
        ] {
            let html = crate::canvas::with_prefix(canvas, || {
                thread_local!(static CAN: std::cell::Cell<GithubCan> = std::cell::Cell::new(GithubCan::default()));
                CAN.with(|c| c.set(can));
                render_github(|| GithubView {
                    app_status: "Connected to acme as saturn-acme[bot] · by Alice".into(),
                    can: CAN.with(|c| c.get()),
                    ..unmanaged_github()
                })
            });
            let section = html.split("id=\"github-connection\"").nth(1).unwrap();
            let status = section
                .find("<p class=\"connection-state\"")
                .expect("status line");
            let row = section
                .find("<div class=\"github-row github-actions-row\"")
                .expect("actions row");
            assert!(status < row, "{canvas}");
            let between = &section[status..row];
            assert!(!between.contains("ui-actions"), "{canvas}: {between}");
            assert!(section[row..].contains("More GitHub actions"));
        }
    }
}
/// Pool Apply keeps the in-place confirm's reserved width in every mode, so
/// switching between Selected and All/None never moves Discard.
#[test]
fn pool_apply_keeps_one_width_in_every_mode() {
    let shell = include_str!("../../../../assets/ui-shell.css");
    let connections = include_str!("../../../../assets/ui-connections.css");
    assert!(shell.contains(".saturn-ui .ui-inline-confirm{min-width:7.5rem;"));
    assert!(connections.contains(
        "#settings-github .github-pool-actions [aria-label=\"Apply repositories\"]{min-width:7.5rem}"
    ));
    for mode in [PoolMode::Selected, PoolMode::All, PoolMode::None] {
        thread_local!(static MODE: std::cell::Cell<PoolMode> = const { std::cell::Cell::new(PoolMode::Selected) });
        MODE.with(|m| m.set(mode));
        let html = render_github(|| GithubView {
            pool_mode: MODE.with(|m| m.get()),
            can: every_github_change(),
            ..unmanaged_github()
        });
        let actions = html
            .split("class=\"ui-actions github-pool-actions\"")
            .nth(1)
            .expect("pool actions");
        let end = actions.find("</div>").unwrap();
        assert!(
            actions[..end].contains("aria-label=\"Apply repositories\""),
            "{mode:?}"
        );
    }
}
#[test]
fn mcp_command_renders_path_and_remove_and_empty_placeholder() {
    let html = render(|| {
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true, mcp_commands: vec![McpCommandView { path: "/nix/store/abc-nodejs/bin/node".into(), added: "Synthetic date".into(), ..Default::default() }], ..Default::default() }, on_intent: |_| {}, initial: "mcp:/nix/store/abc-nodejs/bin/node".to_string() } }
    });
    assert!(html.contains("/nix/store/abc-nodejs/bin/node"));
    assert!(html.contains("Remove from MCP allowlist…"));
    assert!(html.contains("MCP command · Approved"));
    assert!(!html.contains("None approved"));
    let empty = render(|| {
        rsx! { ConnectionsView { data: ConnectionsData { loaded: true, ..Default::default() }, on_intent: |_| {} } }
    });
    assert!(empty.contains("None approved"));
}
