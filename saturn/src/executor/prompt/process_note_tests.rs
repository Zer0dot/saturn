use super::super::setup::BatchItem;
use super::super::ExecutorContext;
use crate::db::{self, MessageSender};
use crate::prefix::NoticeKind;
use genai::chat::{ChatMessage, ContentPart};

const NOTE: &str = "Your background processes still running";

struct Sleeper(std::process::Child);
impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn texts(messages: &[ChatMessage]) -> String {
    format!("{messages:?}")
}

async fn turn(
    executor: &ExecutorContext,
    agent: &db::Agent,
    payload: &str,
) -> (Vec<ChatMessage>, String) {
    let message = db::create_message(
        &executor.pool,
        db::NewMessage::new(&MessageSender::User("u1".into()), &agent.id, payload),
    )
    .await
    .unwrap();
    let batch = vec![BatchItem {
        message,
        user_parts: vec![ContentPart::from_text(payload)],
        from_label: "user:u1:Ada".into(),
    }];
    let history = db::get_history_messages(&executor.pool, &agent.id)
        .await
        .unwrap();
    let tap = crate::test_support::tap(&executor.events, &agent.id).await;
    let (_tx, mut rx) = tokio::sync::watch::channel(None);
    let (messages, appended, _) = executor
        .build_message_history(
            agent,
            &batch,
            history,
            &super::super::github_auth::GithubAccess::Unavailable,
            &mut Default::default(),
            &mut rx,
        )
        .await
        .unwrap();
    assert_eq!(appended, 1);
    let emitted = format!("{:?}", crate::test_support::queued(&tap));
    (messages, emitted)
}

async fn reply(pool: &sqlx::SqlitePool, agent: &db::Agent) {
    db::append_history_message(pool, &agent.id, &ChatMessage::assistant("ok"), None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn note_is_a_runtime_row_written_on_change_and_keeps_the_prefix_stable() {
    let pool = crate::test_support::pool().await;
    let agent = crate::test_support::agent(&pool, "Bg").await;
    let executor = ExecutorContext::for_tests(pool.clone(), Default::default());

    let (quiet, _) = turn(&executor, &agent, "first").await;
    assert!(!texts(&quiet).contains(NOTE));
    reply(&pool, &agent).await;

    let marker = crate::agent_processes::marker(&pool, &agent.id)
        .await
        .unwrap();
    let mut sleeper = Sleeper(
        std::process::Command::new("sleep")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .arg("300")
            .env(crate::agent_processes::OWNER_ENV, marker)
            .spawn()
            .unwrap(),
    );
    let (busy, emitted) = turn(&executor, &agent, "second").await;
    let request = texts(&busy);
    assert!(request.contains(NOTE), "{request}");
    assert!(request.contains(&format!("{} `sleep 300`", sleeper.0.id())));
    assert!(emitted.contains(NOTE), "the note row is emitted: {emitted}");
    reply(&pool, &agent).await;

    let (next, _) = turn(&executor, &agent, "third").await;
    assert_eq!(
        texts(&next[..busy.len()]),
        texts(&busy),
        "the next request extends the previous one unchanged"
    );
    assert_eq!(texts(&next).matches(NOTE).count(), 1, "unchanged set");

    let entries = db::get_history_entries(&pool, &agent.id, 50, 0, Default::default())
        .await
        .unwrap();
    let second = entries
        .iter()
        .find(|e| e.to_string().contains("second"))
        .unwrap();
    assert_eq!(second["origin"], "user");
    assert!(!second.to_string().contains(NOTE), "user bubble: {second}");
    let notes: Vec<_> = entries
        .iter()
        .filter(|e| e.to_string().contains(NOTE))
        .collect();
    assert_eq!(notes.len(), 1, "{entries:?}");
    assert_eq!(notes[0]["from"], "system");
    assert_eq!(notes[0]["origin"], "runtime");
    assert_eq!(notes[0]["role"], "System");
    let tagged = db::latest_notice(&pool, &agent.id, NoticeKind::Processes).await;
    assert!(tagged.unwrap().is_some());
    assert!(notes[0].get("message_id").is_none_or(|id| id.is_null()));
    let inbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE to_agent = ?")
        .bind(&agent.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(inbox, 3, "the note never enters the inbox");

    sleeper.0.kill().unwrap();
    sleeper.0.wait().unwrap();
    reply(&pool, &agent).await;
    let (after, _) = turn(&executor, &agent, "fourth").await;
    assert!(texts(&after).contains("have all exited"), "{after:?}");
    reply(&pool, &agent).await;
    let (settled, _) = turn(&executor, &agent, "fifth").await;
    assert_eq!(texts(&settled).matches("have all exited").count(), 1);
}

#[tokio::test]
async fn a_fork_inherits_the_parents_note_and_notes_no_exit() {
    let pool = crate::test_support::pool().await;
    let parent = crate::test_support::agent(&pool, "Parent").await;
    db::append_history_message(&pool, &parent.id, &ChatMessage::user("hi"), None, None)
        .await
        .unwrap();
    let note = format!("[runtime] {NOTE} (1): 7 `sleep 300`.");
    for note in [ChatMessage::user(&note), ChatMessage::system(&note)] {
        db::append_history_message(&pool, &parent.id, &note, None, Some("system"))
            .await
            .unwrap();
    }
    let snapshot = db::get_latest_history_rowid(&pool, &parent.id)
        .await
        .unwrap();
    let fork = db::create_ephemeral_agent(
        &pool, "Fork", None, None, None, None, None, None, &parent.id, snapshot,
    )
    .await
    .unwrap();
    let inherited = db::get_history_messages(&pool, &fork.id).await.unwrap();
    assert!(texts(&inherited).contains("hi"), "{inherited:?}");
    assert!(texts(&inherited).contains(NOTE), "{inherited:?}");
    let executor = ExecutorContext::for_tests(pool.clone(), Default::default());
    let (first, _) = turn(&executor, &fork, "go").await;
    assert!(!texts(&first).contains("have all exited"), "{first:?}");
}
