//! Locks the `github_repo_grant` callback: Approve adds the repo to the
//! asking agent's extras, Deny adds nothing, and neither applies once the
//! installation it was asked under is gone. Exercises the real
//! `handle_callback_response` → `handle_github_repo_grant` dispatch path.

use crate::common::{create_test_agent, Api};
use crate::support::{answer, grant_ask, user_id};
use saturn::db;
use serde_json::json;

#[tokio::test]
async fn repo_grant_applies_only_on_approve_under_the_asked_installation() {
    // The repo was checked against installation 42; under 43 it may not exist.
    for (answer_with, installation, granted) in [
        ("Approve", 42, true),
        ("Deny", 42, false),
        ("Approve", 43, false),
    ] {
        let why = format!("{answer_with} under installation {installation}");
        let (api, pool) = Api::authed().await;
        let user = user_id(&pool, "test_user").await;
        let agent = create_test_agent(&pool, "Asker", None).await;
        let full_name = "acme/backend";
        let purpose_ref = json!({"repo_id": 555, "full_name": full_name, "installation_id": 42});
        let question = format!("Grant write access to {full_name} for this agent?");
        let cb = grant_ask(
            &pool,
            &agent.id,
            Some(&user),
            &question,
            "github_repo_grant",
            &purpose_ref.to_string(),
        )
        .await;
        db::save_github_installation(
            &pool,
            installation,
            "acme",
            Some("Organization"),
            "saturn-app",
            "saturn-app[bot]",
            Some(1),
            Some("all"),
            None,
        )
        .await
        .unwrap();

        answer(&api, &agent.id, &cb.id, answer_with).await;

        let extras = db::get_agent_repo_extras(&pool, &agent.id).await.unwrap();
        let extras: Vec<(i64, &str)> = extras
            .iter()
            .map(|r| (r.id, r.full_name.as_str()))
            .collect();
        let expected = if granted {
            vec![(555, full_name)]
        } else {
            vec![]
        };
        assert_eq!(extras, expected, "{why}");
    }
}
