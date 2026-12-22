//! Locks the `private_host_grant` callback: Approve records the (host, ip)
//! pairs, Deny records nothing, and a payload carrying a hard-denied address
//! is refused even though the tool would never have minted one. Exercises the
//! real `handle_callback_response` → `handle_private_host_grant` dispatch.

use crate::common::{create_test_agent, Api};
use crate::support::{answer, grant_ask, user_id};
use saturn::db;
use serde_json::json;

#[tokio::test]
async fn host_grant_records_only_approved_allowed_addresses() {
    // The tool refuses metadata addresses and the guard rejects them before
    // any grant lookup; the handler must not persist one either.
    let metadata: &[&str] = &["10.1.2.3", "169.254.169.254"];
    let cases: [(&str, &str, &[&str], bool); 4] = [
        ("Approve", "nas.internal", &["10.1.2.3"], true),
        ("Deny", "nas.internal", &["10.1.2.3"], false),
        ("Approve", "evil.internal", metadata, false),
        ("Approve", "nas.internal", &[], false),
    ];
    for (answer_with, host, ips, granted) in cases {
        let why = format!("{answer_with} {host} {ips:?}");
        let (api, pool) = Api::authed().await;
        let user = user_id(&pool, "test_user").await;
        let agent = create_test_agent(&pool, "asker", None).await;
        let question = format!("Allow this agent to send requests to {host}?");
        let purpose_ref = json!({ "host": host, "ips": ips }).to_string();
        let cb = grant_ask(
            &pool,
            &agent.id,
            Some(&user),
            &question,
            "private_host_grant",
            &purpose_ref,
        )
        .await;

        answer(&api, &agent.id, &cb.id, answer_with).await;

        let grants = db::get_agent_host_grants(&pool, &agent.id).await.unwrap();
        let grants: Vec<(&str, &str)> = grants
            .iter()
            .map(|g| (g.host.as_str(), g.ip.as_str()))
            .collect();
        let expected: Vec<(&str, &str)> = match granted {
            true => ips.iter().map(|ip| (host, *ip)).collect(),
            false => Vec::new(),
        };
        assert_eq!(grants, expected, "{why}");
    }
}
