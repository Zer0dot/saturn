//! Opt-in, model-free exporter for independently supplied Scout evaluation cases.
//! Set `SATURN_SCOUT_EVAL_INPUT` and `SATURN_SCOUT_EVAL_OUTPUT`; ordinary test
//! runs are a no-op. This only renders production candidate briefs and never
//! reads a rubric or calls a model.

use saturn::db::{AttachedBy, AttachedSkill, Skill};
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

fn skill(name: &str, description: &str) -> Skill {
    Skill {
        name: name.into(),
        description: description.into(),
        when_to_use: None,
        argument_hint: None,
        allowed_tools_json: None,
        source_dir: name.into(),
        disable_model_invocation: false,
        user_invocable: true,
        model: None,
        effort: None,
        created_by_agent_id: None,
        created_at: 1,
        updated_at: 1,
        last_used_at: None,
    }
}

fn attached(rows: &[Value]) -> Vec<AttachedSkill> {
    rows.iter()
        .map(|row| AttachedSkill {
            skill: skill(
                row["name"].as_str().unwrap(),
                row["description"].as_str().unwrap(),
            ),
            attached_at: NOW - age_seconds(row["attached_age"].as_str().unwrap()),
            attached_by: match row["attached_by"].as_str().unwrap() {
                "user" => AttachedBy::User,
                "self" => AttachedBy::SelfAttached,
                "scout" => AttachedBy::Scout,
                other => panic!("unsupported attached_by: {other}"),
            },
            attachment_last_used_at: row["last_used_age"]
                .as_str()
                .map(|age| NOW - age_seconds(age)),
            use_count: row["use_count"].as_i64().unwrap(),
        })
        .collect()
}

fn export_case(
    id: &str,
    parent: &Value,
    history: &Value,
    attached_rows: &[Value],
    catalog_rows: &[Value],
    recent_rows: &[Value],
    suffix: &str,
) -> Value {
    let attached = attached(attached_rows);
    let catalog: Vec<(String, String)> = catalog_rows
        .iter()
        .map(|row| {
            (
                row["name"].as_str().unwrap().to_string(),
                row["description"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let recent: Vec<(String, String, i64)> = recent_rows
        .iter()
        .filter(|row| row["action"] == "detach")
        .map(|row| {
            (
                row["skill"].as_str().unwrap().to_string(),
                row["rationale"].as_str().unwrap().to_string(),
                NOW - age_seconds(row["age"].as_str().unwrap()),
            )
        })
        .collect();
    let brief = saturn::skills::scout::render_scout_brief_for_evaluation(
        parent["title"].as_str().unwrap(),
        &attached,
        &catalog,
        &recent,
        NOW,
    );
    json!({
        "id": id,
        "parent": parent,
        "inherited_history": history,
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
    for scenario in suite["scenarios"].as_array().unwrap() {
        let id = scenario["id"].as_str().unwrap();
        let parent = &scenario["parent"];
        if let Some(phases) = scenario["phases"].as_array() {
            for phase in phases {
                cases.push(export_case(
                    &format!("{id}:{}", phase["phase"].as_str().unwrap()),
                    parent,
                    &phase["inherited_history"],
                    phase["attached"].as_array().unwrap(),
                    phase["catalog"].as_array().unwrap(),
                    phase["recent_scout_history"].as_array().unwrap(),
                    suffix,
                ));
            }
        } else {
            cases.push(export_case(
                id,
                parent,
                &scenario["inherited_history"],
                scenario["attached"].as_array().unwrap(),
                scenario["catalog"].as_array().unwrap(),
                scenario["recent_scout_history"].as_array().unwrap(),
                suffix,
            ));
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
