//! Who may change a skill another canvas created: nobody while that canvas
//! exists, anybody once it is deleted.

use saturn::api::AppState;
use saturn::config::Config;
use saturn::db;
use saturn::skills::ownership::{self, Denial};
use saturn::tools::ToolResult;
use serde_json::{json, Value};

struct Host {
    _dir: tempfile::TempDir,
    a: (AppState, Config),
    b: (AppState, Config),
}

/// Canvases `a` and `b`, both registered, over one store and skills dir.
async fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("user.db");
    let mut config = crate::common::test_config();
    config.skills.dir = dir.path().join("skills").display().to_string();
    let mut canvases = Vec::new();
    for (ordinal, id) in [(1, "a"), (2, "b")] {
        let (_, state) =
            crate::common::test_app_on_user_store(config.clone(), dir.path(), &store, id).await;
        sqlx::query("INSERT INTO us.canvases VALUES (?, ?, ?, 'members', NULL, 0)")
            .bind(id)
            .bind(id)
            .bind(ordinal)
            .execute(&state.pool)
            .await
            .unwrap();
        let config = (*state.config).clone();
        canvases.push((state, config));
    }
    let b = canvases.pop().unwrap();
    let a = canvases.pop().unwrap();
    Host { _dir: dir, a, b }
}

async fn call(canvas: &(AppState, Config), agent: &str, tool: &str, args: Value) -> ToolResult {
    crate::common::exec_tool_with(&canvas.0.pool, agent, &canvas.1, tool, args).await
}

fn error(result: ToolResult) -> String {
    match result {
        ToolResult::Error(error) => error,
        _ => panic!("expected the tool to refuse"),
    }
}

fn success(result: ToolResult) -> Value {
    match result {
        ToolResult::Success(value) => value,
        ToolResult::Error(error) => panic!("tool failed: {error}"),
        ToolResult::SuccessWithBinary(_, _) => panic!("unexpected binary result"),
    }
}

/// An agent on canvas `a` authors `guide`; returns an agent on canvas `b`.
async fn guide_from_a(host: &Host) -> String {
    let author = crate::common::create_test_agent(&host.a.0.pool, "Author", None).await;
    success(
        call(
            &host.a,
            &author.id,
            "create_skill",
            json!({"name": "guide", "description": "Canvas A guide", "body": "a\n"}),
        )
        .await,
    );
    crate::common::create_test_agent(&host.b.0.pool, "Visitor", None)
        .await
        .id
}

async fn browsed_owner(host: &Host, agent: &str) -> Value {
    let browsed = success(call(&host.b, agent, "browse_skills", json!({})).await);
    browsed["skills"][0]["owner"].clone()
}

#[tokio::test]
async fn a_live_canvas_keeps_its_agents_skills_from_other_canvases_agents() {
    let host = host().await;
    let visitor = guide_from_a(&host).await;

    let update = error(
        call(
            &host.b,
            &visitor,
            "update_skill",
            json!({"name": "guide", "body": "b\n"}),
        )
        .await,
    );
    let delete = error(call(&host.b, &visitor, "delete_skill", json!({"name": "guide"})).await);

    assert!(update.contains("fork_skill"), "{update}");
    assert!(delete.contains("another canvas"), "{delete}");
    let skill = db::get_skill(&host.b.0.pool, "guide")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skill.description, "Canvas A guide");
    assert_eq!(
        ownership::edit_denial(&host.b.0.pool, &skill, &visitor, "b")
            .await
            .unwrap(),
        Some(Denial::OtherCanvas)
    );
    assert_eq!(
        browsed_owner(&host, &visitor).await,
        json!({"id": null, "title": null, "status": "other_canvas"})
    );
    success(
        call(
            &host.b,
            &visitor,
            "fork_skill",
            json!({"source": "guide", "name": "guide-b"}),
        )
        .await,
    );
    success(
        call(
            &host.b,
            &visitor,
            "update_skill",
            json!({"name": "guide-b", "body": "b\n"}),
        )
        .await,
    );
}

#[tokio::test]
async fn a_deleted_canvas_leaves_its_skills_to_every_agent() {
    let host = host().await;
    let visitor = guide_from_a(&host).await;
    sqlx::query("INSERT INTO us.canvas_members VALUES ('a', 'owner', 'owner', NULL, 0)")
        .execute(&host.a.0.pool)
        .await
        .unwrap();
    assert!(db::retire_canvas(&host.a.0.pool, "a", "owner")
        .await
        .unwrap());

    assert_eq!(browsed_owner(&host, &visitor).await["status"], "terminated");
    success(
        call(
            &host.b,
            &visitor,
            "update_skill",
            json!({"name": "guide", "description": "Adopted guide"}),
        )
        .await,
    );
    let skill = db::get_skill(&host.b.0.pool, "guide")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skill.description, "Adopted guide");
    success(call(&host.b, &visitor, "delete_skill", json!({"name": "guide"})).await);
    assert!(db::get_skill(&host.a.0.pool, "guide")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn without_a_registry_another_canvas_owner_stays_live() {
    let pool = crate::common::test_pool().await;
    let caller = crate::common::create_test_agent(&pool, "Caller", None).await;
    // An owner terminated here would release the skill if this canvas made it.
    let owner = crate::common::create_test_agent(&pool, "Owner", None).await;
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
