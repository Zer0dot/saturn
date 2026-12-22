//! Who may change a skill another canvas created: nobody while that canvas
//! exists, anybody once it is deleted.

use crate::common::{create_test_agent, exec, test_pool, ToolResultExt, ToolRig};
use crate::support::Store;
use saturn::db;
use saturn::skills::ownership::{self, Denial};
use serde_json::{json, Value};

/// Registered canvases `a` and `b` over one store and skills dir.
struct Host {
    _store: Store,
    a: ToolRig,
    b: ToolRig,
}

async fn host() -> Host {
    let store = Store::new();
    let mut rigs = Vec::new();
    for (ordinal, id) in [("1", "a"), ("2", "b")] {
        let (_, state) = store.runtime(id).await;
        let sql = "INSERT INTO us.canvases VALUES (?, ?, ?, 'members', NULL, 0)";
        exec(&state.pool, sql, &[id, id, ordinal]).await;
        rigs.push(ToolRig::with_config(&state.pool, (*state.config).clone()));
    }
    let b = rigs.pop().unwrap();
    let a = rigs.pop().unwrap();
    Host {
        _store: store,
        a,
        b,
    }
}

/// An agent on canvas `a` authors `guide`; returns an agent on canvas `b`.
async fn guide_from_a(host: &Host) -> String {
    let author = create_test_agent(&host.a.pool, "Author", None).await;
    let args = json!({"name": "guide", "description": "Canvas A guide", "body": "a\n"});
    host.a.run(&author.id, "create_skill", args).await.ok();
    create_test_agent(&host.b.pool, "Visitor", None).await.id
}

async fn browsed_owner(host: &Host, agent: &str) -> Value {
    let browsed = host.b.run(agent, "browse_skills", json!({})).await.ok();
    browsed["skills"][0]["owner"].clone()
}

#[tokio::test]
async fn a_live_canvas_keeps_its_agents_skills_from_other_canvases_agents() {
    let host = host().await;
    let visitor = guide_from_a(&host).await;
    let b = &host.b;

    let args = json!({"name": "guide", "body": "b\n"});
    let update = b.run(&visitor, "update_skill", args).await.err();
    let args = json!({"name": "guide"});
    let delete = b.run(&visitor, "delete_skill", args).await.err();

    assert!(update.contains("fork_skill"), "{update}");
    assert!(delete.contains("another canvas"), "{delete}");
    let skill = db::get_skill(&b.pool, "guide").await.unwrap().unwrap();
    assert_eq!(skill.description, "Canvas A guide");
    assert_eq!(
        ownership::edit_denial(&b.pool, &skill, &visitor, "b")
            .await
            .unwrap(),
        Some(Denial::OtherCanvas)
    );
    assert_eq!(
        browsed_owner(&host, &visitor).await,
        json!({"id": null, "title": null, "status": "other_canvas"})
    );
    let args = json!({"source": "guide", "name": "guide-b"});
    b.run(&visitor, "fork_skill", args).await.ok();
    let args = json!({"name": "guide-b", "body": "b\n"});
    b.run(&visitor, "update_skill", args).await.ok();
}

#[tokio::test]
async fn a_deleted_canvas_leaves_its_skills_to_every_agent() {
    let host = host().await;
    let visitor = guide_from_a(&host).await;
    let sql = "INSERT INTO us.canvas_members VALUES ('a', 'owner', 'owner', NULL, 0)";
    exec(&host.a.pool, sql, &[]).await;
    assert!(db::retire_canvas(&host.a.pool, "a", "owner").await.unwrap());

    assert_eq!(browsed_owner(&host, &visitor).await["status"], "terminated");
    let args = json!({"name": "guide", "description": "Adopted guide"});
    host.b.run(&visitor, "update_skill", args).await.ok();
    let skill = db::get_skill(&host.b.pool, "guide").await.unwrap().unwrap();
    assert_eq!(skill.description, "Adopted guide");
    let args = json!({"name": "guide"});
    host.b.run(&visitor, "delete_skill", args).await.ok();
    assert!(db::get_skill(&host.a.pool, "guide")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn without_a_registry_another_canvas_owner_stays_live() {
    let pool = test_pool().await;
    let caller = create_test_agent(&pool, "Caller", None).await;
    // An owner terminated here would release the skill if this canvas made it.
    let owner = create_test_agent(&pool, "Owner", None).await;
    assert!(db::force_terminate_agent(&pool, &owner.id).await.unwrap());
    let skill = db::Skill {
        name: "elsewhere".into(),
        description: "Made on another canvas".into(),
        when_to_use: None,
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: "elsewhere".into(),
        disable_model_invocation: false,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: Some(owner.id.clone()),
        created_at: 1,
        updated_at: 1,
        last_used_at: None,
    };
    assert!(db::claim_skill(&pool, &skill, "gone").await.unwrap());

    assert_eq!(
        ownership::edit_denial(&pool, &skill, &caller.id, "default")
            .await
            .unwrap(),
        Some(Denial::OtherCanvas)
    );
}
