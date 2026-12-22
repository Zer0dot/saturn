//! Opt-in, model-free exporter for independently supplied Scout evaluation cases.
//! Set `SATURN_SCOUT_EVAL_INPUT` and `SATURN_SCOUT_EVAL_OUTPUT`; ordinary test
//! runs are a no-op. This only renders production candidate briefs and never
//! reads a rubric or calls a model.

use crate::support::row;
use saturn::db::{AttachedBy, AttachedSkill};
use serde_json::{json, Value};
use std::path::Path;

const NOW: i64 = 2_000_000_000;

fn age_seconds(value: &str) -> i64 {
    let mut parts = value.split_whitespace();
    let count: i64 = parts.next().unwrap().parse().unwrap();
    match parts.next().unwrap() {
        "day" | "days" => count * 86_400,
        "hour" | "hours" => count * 3_600,
        "minute" | "minutes" => count * 60,
        other => panic!("unsupported age unit: {other}"),
    }
}

fn str_of<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap()
}

fn rows<'a>(case: &'a Value, key: &str) -> &'a Vec<Value> {
    case[key].as_array().unwrap()
}

fn attached(rows: &[Value]) -> Vec<AttachedSkill> {
    rows.iter()
        .map(|r| AttachedSkill {
            skill: row(str_of(r, "name"), str_of(r, "description")),
            attached_at: NOW - age_seconds(str_of(r, "attached_age")),
            attached_by: match str_of(r, "attached_by") {
                "user" => AttachedBy::User,
                "self" => AttachedBy::SelfAttached,
                "scout" => AttachedBy::Scout,
                other => panic!("unsupported attached_by: {other}"),
            },
            attachment_last_used_at: r["last_used_age"]
                .as_str()
                .map(|age| NOW - age_seconds(age)),
            use_count: r["use_count"].as_i64().unwrap(),
        })
        .collect()
}

/// One exported case: `case` is a scenario, or one phase of it.
fn export_case(id: &str, parent: &Value, case: &Value, suffix: &str) -> Value {
    let catalog: Vec<(String, String)> = rows(case, "catalog")
        .iter()
        .map(|r| (str_of(r, "name").into(), str_of(r, "description").into()))
        .collect();
    let recent: Vec<(String, String, i64)> = rows(case, "recent_scout_history")
        .iter()
        .filter(|r| r["action"] == "detach")
        .map(|r| {
            let at = NOW - age_seconds(str_of(r, "age"));
            (str_of(r, "skill").into(), str_of(r, "rationale").into(), at)
        })
        .collect();
    let brief = saturn::skills::scout::render_scout_brief_for_evaluation(
        str_of(parent, "title"),
        &attached(rows(case, "attached")),
        &catalog,
        &recent,
        NOW,
    );
    json!({
        "id": id,
        "parent": parent,
        "inherited_history": case["inherited_history"],
        "candidate_brief": brief,
        "read_only_suffix": suffix,
    })
}

#[test]
fn export_independent_scout_eval_inputs_when_requested() {
    let Ok(input_path) = std::env::var("SATURN_SCOUT_EVAL_INPUT") else {
        return;
    };
    let output_path = std::env::var("SATURN_SCOUT_EVAL_OUTPUT")
        .expect("SATURN_SCOUT_EVAL_OUTPUT is required with SATURN_SCOUT_EVAL_INPUT");
    let suite: Value = serde_json::from_slice(&std::fs::read(&input_path).unwrap()).unwrap();
    let suffix = suite["evaluation_protocol"]["read_only_suffix"]
        .as_str()
        .unwrap();
    let mut cases = Vec::new();
    for scenario in rows(&suite, "scenarios") {
        let id = str_of(scenario, "id");
        let parent = &scenario["parent"];
        match scenario["phases"].as_array() {
            Some(phases) => {
                for phase in phases {
                    let phase_id = format!("{id}:{}", str_of(phase, "phase"));
                    cases.push(export_case(&phase_id, parent, phase, suffix));
                }
            }
            None => cases.push(export_case(id, parent, scenario, suffix)),
        }
    }
    let detach_tool = saturn::tools::get_tool_definitions()
        .into_iter()
        .find(|tool| tool.name.as_str() == "detach_skill")
        .expect("production detach_skill definition");
    let output = json!({
        "detach_tool": detach_tool,
        "suite": suite["suite"],
        "candidate_head": std::env::var("SATURN_SCOUT_EVAL_HEAD").ok(),
        "input_path": Path::new(&input_path).file_name().unwrap().to_str().unwrap(),
        "cases": cases,
    });
    std::fs::write(output_path, serde_json::to_vec_pretty(&output).unwrap()).unwrap();
}
