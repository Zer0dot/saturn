//! Combinations: any order of the changes the other scenarios make one by one.
//! Workstreams are left out: a member only sees messages tagged for it.

use super::kit::{blocks, call, calls, failure, quick_shells, search, text, Talk, Wire, World};
use super::openai::{look, said, thought, LEFT, RIGHT};
use super::replay::{attach, PNG};
use super::rewind::rewind_to;
use super::tools::{http_tool, McpServer};
use super::{cause, pin_skill, verdict, Cause, Part, LIFTING, WIRES};
use crate::common::agent_row;
use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use saturn::approval::{self, rules::Rules, Mode};
use saturn::credentials::encrypt;
use saturn::db;
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Parallel,
    ProviderError,
    Rename,
    UserRename,
    Skill,
    Shell,
    Integration,
    Mcp,
    Github,
    Approval,
    Restart,
    Image,
    Silence,
    Instructions,
    Move,
    Items,
    Account,
    Rewind,
}

const OPS: [Op; 18] = [
    Op::Parallel,
    Op::ProviderError,
    Op::Rename,
    Op::UserRename,
    Op::Rewind,
    Op::Skill,
    Op::Shell,
    Op::Integration,
    Op::Mcp,
    Op::Github,
    Op::Approval,
    Op::Restart,
    Op::Image,
    Op::Silence,
    Op::Instructions,
    Op::Move,
    Op::Items,
    Op::Account,
];

/// What those operations run into. The other scenarios require each to show;
/// here an ordering may hide it.
const CAUSES: [Cause; 17] = [
    cause("V1", Part::Merged, "tool_use_id"),
    cause("V2", Part::Messages, "Provider error"),
    cause("V2", Part::Messages, "Your name has been changed"),
    cause("V2", Part::Messages, "The user formerly called"),
    cause("V2", Part::Messages, "The user attached the skill"),
    cause("V3", Part::System, "Provider error").on(LIFTING),
    cause("V3", Part::System, "Your name has been changed").on(LIFTING),
    cause("V3", Part::System, "The user formerly called").on(LIFTING),
    cause("V3", Part::System, "The user attached the skill").on(LIFTING),
    cause("V4", Part::System, "running=true"),
    cause("V7", Part::Messages, "chart-"),
    cause("V11", Part::Merged, "Type: Standard"),
    cause("V12", Part::System, "GitHub is authenticated"),
    cause("V15", Part::System, "`pinned-"),
    cause("V18", Part::Messages, "previous turn ended"),
    cause("V19", Part::System, "You are '"),
    cause("V20", Part::System, "Auto mode reviews"),
];

/// The turns that a rewind can cut.
#[derive(Default)]
struct Past {
    turns: Vec<Done>,
    /// Whether one was cut that only a notice told of a change.
    lost_news: bool,
}

struct Done {
    op: Op,
    /// Of the last row before it.
    seq: i64,
    /// How many requests came before it.
    asked: usize,
    new_prompt: bool,
}

/// Cuts up to `count` turns and returns whether they hold a new prompt. A move
/// among them stays: only the request after it may lose reasoning.
async fn cut(talk: &mut Talk, past: &mut Past, count: usize) -> bool {
    let turns = past.turns.iter().rev().take(count);
    let moved = |turn: &&Done| matches!(turn.op, Op::Move | Op::Account);
    let count = turns.take_while(|turn| !moved(turn)).count();
    let cut = past.turns.split_off(past.turns.len() - count);
    let news = |turn: &Done| matches!(turn.op, Op::Rename | Op::UserRename | Op::Skill);
    past.lost_news |= cut.iter().any(news);
    let Some(first) = cut.first() else {
        return false;
    };
    // Notices before the message stay, as when a user edits it.
    let sql = "SELECT MIN(seq) FROM agent_history \
               WHERE agent_id = ? AND message_id IS NOT NULL AND seq > ?";
    let message = sqlx::query_scalar(sql).bind(&talk.id).bind(first.seq);
    let message = message.fetch_one(&talk.world.state.pool).await.unwrap();
    rewind_to(talk, message, first.asked).await;
    let new_prompt = cut.iter().any(|turn| turn.new_prompt);
    if new_prompt {
        talk.world.allow_new_prompt();
    }
    new_prompt
}

async fn perform(talk: &mut Talk, wire: Wire, op: Op, step: usize, past: &mut Past) {
    let world = talk.world.clone();
    let pool = &world.state.pool;
    let agent = format!("/api/v1/agents/{}", talk.id);
    let tell = |body| {
        let (api, uri) = (world.api.clone(), agent.clone());
        async move {
            api.put(&uri, body).await.ok();
        }
    };
    let plain = || vec![search(), text("ok")];
    let mut new_prompt = op == Op::Instructions;
    let replies = match op {
        Op::Parallel => {
            let look = |query| ("search_agents", json!({ "query": query }));
            let both = calls(vec![look("left"), look("right")]);
            vec![both.saying("Looking twice."), text("both")]
        }
        Op::ProviderError => vec![failure(503), search(), text("found")],
        Op::Rename => {
            let title = json!({"title":format!("Name {step}")});
            vec![search().after(tell(title)), search(), text("ok")]
        }
        Op::UserRename => {
            talk.user_turn("it is me", plain()).await;
            let rename = world.rename_user(&format!("Person {step}"));
            vec![search().after(rename), search(), text("ok")]
        }
        Op::Skill => {
            let name = format!("skill-{step}");
            pin_skill(pool, &talk.id, &name).await;
            db::detach_skill(pool, &talk.id, &name).await.unwrap();
            let (api, uri) = (world.api.clone(), format!("{agent}/skills/{name}"));
            let attach = async move {
                let attached = api.post(&uri, json!({})).await;
                attached.is(axum::http::StatusCode::CREATED);
            };
            vec![search().after(attach), search(), text("ok")]
        }
        Op::Shell => {
            let serve = call("bash", json!({"command":"exec sleep 300"}));
            vec![serve, search(), text("serving")]
        }
        Op::Integration => {
            let made = http_tool(&format!("tool_{step}"));
            let create = call("create_http_integration", made);
            vec![create, search(), text("made")]
        }
        Op::Mcp => {
            let server = McpServer::attached_to(talk, &format!("server_{step}")).await;
            server.connect(&world, Some(&["list"])).await;
            plain()
        }
        Op::Github => {
            let token = encrypt(&world.state.credential_key, "ghp_fixture");
            let login = format!("octocat-{step}");
            let saved = db::save_github_pat(pool, &token, &login, Some(1), None).await;
            saved.unwrap();
            plain()
        }
        Op::Approval => {
            let mode = [Mode::Auto, Mode::Off][step % 2];
            let saved = approval::save_settings(pool, mode, &Rules::default(), None).await;
            saved.unwrap();
            plain()
        }
        Op::Restart => {
            pin_skill(pool, &talk.id, &format!("pinned-{step}")).await;
            world.restart();
            plain()
        }
        Op::Image => {
            attach(talk, &[(&format!("chart-{step}.png"), PNG)]).await;
            plain()
        }
        Op::Silence => vec![text("").bare().unkept()],
        Op::Instructions => {
            tell(json!({"system_prompt":format!("Rule {step}.")})).await;
            world.allow_new_prompt();
            plain()
        }
        Op::Move => {
            let away = step.is_multiple_of(2);
            world.move_to(away.then(|| format!("https://host-{step}.test/v1/")));
            plain()
        }
        Op::Items if wire.is_responses() => {
            let mut note = said(&format!("note-{step}"), "Looking twice.");
            note["phase"] = json!("commentary");
            let calls = [("left", LEFT), ("right", RIGHT)];
            let mut round = vec![thought(), note, thought()];
            round.extend(calls.map(|(id, args)| look(&format!("{id}-{step}"), args)));
            vec![blocks(round), text("both")]
        }
        Op::Account if wire == Wire::Codex => {
            world.switch(Wire::Responses);
            talk.turn("on the key", plain()).await;
            world.switch(wire);
            world.sign_in(["acct-1", "acct-2"][step % 2], &format!("token-{step}"));
            plain()
        }
        Op::Rewind => {
            new_prompt = cut(talk, past, 1 + step % 3).await;
            plain()
        }
        Op::Items | Op::Account => plain(),
    };
    let seq = db::get_latest_history_rowid(pool, &talk.id).await.unwrap();
    past.turns.push(Done {
        op,
        seq: seq.unwrap_or_default(),
        asked: talk.seen.len(),
        new_prompt,
    });
    talk.turn(&format!("step {step}"), replies).await;
}

/// Runs `ops` in one conversation and judges each request. Returns whether a
/// rewind cut news that the agent then had to hear again.
async fn converse(wire: Wire, ops: &[Op]) -> bool {
    let world = World::with(wire, quick_shells).await;
    world.private_workspaces();
    let mut talk = world.agent("Busy").await;
    let mut past = Past::default();
    for (step, op) in ops.iter().enumerate() {
        perform(&mut talk, wire, *op, step, &mut past).await;
    }
    talk.turn("finish", vec![text("done")]).await;
    verdict(&mut talk, &CAUSES);

    let name = agent_row(&world.state.pool, &talk.id).await.title;
    let sent = talk.canon().text();
    let last = sent.rfind("Your name ").or(sent.find("You are '"));
    let told = sent[last.unwrap()..].lines().next().unwrap();
    assert!(told.contains(&name), "{ops:?}: not told of {name}");
    // A message and a notice both put the id behind the name.
    if let Some(last) = sent.rfind(" (human user:") {
        let user = world.api.get("/api/v1/me").await.ok()["display_name"].clone();
        let shown = sent[..last].trim_end_matches(['"', '\\']);
        assert!(
            shown.ends_with(user.as_str().unwrap()),
            "{ops:?}: not told of {user}"
        );
    }
    let sql =
        "SELECT skill_name FROM agent_skills WHERE agent_id = ? AND skill_name LIKE 'skill-%'";
    let skills = sqlx::query_scalar(sql).bind(&talk.id);
    let skills: Vec<String> = skills.fetch_all(&world.state.pool).await.unwrap();
    for skill in skills {
        assert!(
            sent.contains(&format!("`{skill}`")),
            "{ops:?}: not told of {skill}"
        );
    }
    past.lost_news
}

#[test]
fn s22_random_orderings_stay_append_only() {
    // Fixed seed: a failure must reproduce, and CI must not flake.
    let config = Config {
        cases: 16,
        max_shrink_iters: 32,
        failure_persistence: None,
        ..Config::default()
    };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let orders = prop::collection::vec(select(OPS.as_slice()), 4..8);
    // Codex alone runs each operation in full.
    let wires = [&[Wire::Codex; 3][..], &WIRES].concat();
    let on_codex = std::cell::RefCell::new(Vec::new());
    let lost_news = std::cell::Cell::new(0);
    let ran = TestRunner::new_with_rng(config, rng).run(&(select(wires), orders), |(wire, ops)| {
        let lost = runtime.block_on(converse(wire, &ops));
        lost_news.set(lost_news.get() + usize::from(lost));
        if wire == Wire::Codex {
            on_codex.borrow_mut().extend(ops);
        }
        Ok(())
    });
    ran.unwrap();
    assert!(lost_news.get() > 1, "the seed hardly ever cut a notice");
    for op in [Op::Items, Op::Account, Op::UserRename] {
        assert!(
            on_codex.borrow().contains(&op),
            "the seed never drew {op:?}"
        );
    }
}
