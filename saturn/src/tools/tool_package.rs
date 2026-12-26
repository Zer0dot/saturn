use super::{tool_action, tool_job, ToolContext, ToolResult};
use crate::{
    events::EventBus,
    prefix::notice,
    tool_catalog::{self, Actor, PinAction},
};
use genai::chat::Tool;
use serde_json::{json, Value};

/// Marks a `use_tool` name as one of the agent's own tools. No package name
/// can hold a colon, so neither kind of call can stand for the other.
pub(crate) const OWN_TOOL: &str = "tool:";

/// The own tool a call of `tool` names, and what it passes to it.
pub(crate) fn own_call<'a>(tool: &str, args: &'a Value) -> Option<(&'a str, Option<&'a Value>)> {
    let name = args.get("name")?.as_str()?.strip_prefix(OWN_TOOL)?;
    (tool == "use_tool").then_some((name, args.get("arguments")))
}

/// The own tool that a call of `tool` runs, and with what: a call without
/// `arguments` only asks for the schema.
pub(crate) fn passed_on<'a>(tool: &str, args: &'a Value) -> Option<(&'a str, &'a Value)> {
    let (name, args) = own_call(tool, args)?;
    Some((name, args?))
}

/// Why `use_tool` runs no package `name`, which may be meant as an own tool.
pub(crate) fn no_package(name: &str, error: &str) -> String {
    format!("{error}. If `{name}` is one of your own tools, call it as `{OWN_TOOL}{name}`.")
}

/// Tells an agent how to call a `tool` that its tool list does not have yet.
pub(super) fn callable_now(tool: &str) -> String {
    format!(
        "Callable now through `use_tool` with the name `{OWN_TOOL}{tool}`; it joins your tool \
         list when your context is next compacted."
    )
}

pub(crate) fn definitions() -> Vec<Tool> {
    let name = || json!({"type":"string", "description":"Exact catalog package name."});
    vec![
        definition("save_tool", "Try the tool before publishing. Save never executes. Share only portable files, no credentials or private data. tool.json: version 1, name, description, executable entrypoint, input_schema, output_schema, optional requirements {platform, dependencies}. JSON stdin/stdout. Fork improvements under a new name.", json!({
            "directory":{"type":"string","description":"Package directory inside your workspace."},
            "forked_from":name(),
        }), &["directory"]),
        definition("browse_tools", "Search the shared executable catalog for summaries and input schemas. Does not run or pin.", json!({
            "query":{"type":"string","description":"Task, capabilities, or exact tool name to search for."},
            "limit":{"type":"integer","minimum":1,"maximum":8},
        }), &["query"]),
        definition("use_tool", "Run a catalog package by exact name with JSON under your workspace and network policy. No pin or publisher authority. `tool:<name>` calls your own tool instead.", json!({
            "name":{"type":"string", "description":"Exact catalog package name, or `tool:<name>` for your own tool that your tool list lacks."},
            "arguments":{"description":"Value matching its input schema; without it, `tool:<name>` returns that schema."},
        }), &["name"]),
        definition("attach_tool", "Pin for ongoing work; never execute. Refreshes after compaction.", json!({"name":name()}), &["name"]),
        definition("detach_tool", "Remove a pin without deleting or executing the package.", json!({"name":name()}), &["name"]),
        definition("swap_tool", "Replace a pin with a fork. Neither name redirects.", json!({"from":name(),"to":name()}), &["from", "to"]),
        definition("recommend_tool", "Tool Scout: suggest for the current task without pinning or running.", json!({"name":name(),"reason":{"type":"string"}}), &["name", "reason"]),
    ]
}

fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Tool {
    Tool::new(name)
        .with_description(description)
        .with_schema(json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        }))
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Missing {key:?}"))
}

async fn invoke(ctx: &ToolContext<'_>, args: &Value) -> Result<Value, String> {
    let name = required(args, "name")?;
    let arguments = args.get("arguments").ok_or("Missing 'arguments'")?;
    let invocation = tool_catalog::resolve(ctx.pool, name)
        .await
        .map_err(|error| no_package(name, &error))?;
    let manifest = &invocation.package.manifest;
    tool_catalog::validate_value(&manifest.input_schema, arguments)
        .map_err(|error| format!("Invalid tool arguments: {error}"))?;
    let result = tool_job::run(ctx, &invocation.package, arguments, |stream| {
        let (reader, writer) = stream.into_split();
        tool_action::serve(ctx, reader, writer)
    })
    .await?;
    tool_catalog::validate_value(&manifest.output_schema, &result)
        .map_err(|error| format!("Invalid tool result: {error}"))?;
    super::tool_output::validate_references(
        ctx,
        &tool_catalog::file_references(&manifest.output_schema, &result),
    )
    .await
    .map_err(|error| format!("Invalid tool output reference: {error}"))?;
    invocation.finish(ctx.pool, true).await.map_err(|error| {
        format!("Tool already ran, but its successful use could not be recorded. Do not replay an effect to recover accounting. {error}")
    })?;
    Ok(result)
}

pub(super) async fn exec(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    match handle(ctx, name, args).await {
        Ok(result) => ToolResult::Success(result),
        Err(error) => ToolResult::Error(error),
    }
}

async fn handle(ctx: &ToolContext<'_>, name: &str, args: &Value) -> Result<Value, String> {
    let canvas = &ctx.skills.canvas_id;
    let actor = match ctx.ephemeral_parent_id {
        Some(parent) => Actor::Scout {
            id: ctx.agent_id,
            parent,
        },
        None => Actor::Agent(ctx.agent_id),
    };
    let _finalization = if matches!(actor, Actor::Scout { .. })
        && super::spec(name).is_some_and(|s| s.fork == super::Fork::SelfGated)
    {
        let guard = crate::interrupt::lock_finalization(ctx.interrupt_map, ctx.agent_id).await;
        if crate::interrupt::terminal_signal_pending(ctx.interrupt_map, ctx.agent_id) {
            return Err("Tool Scout review was stopped".into());
        }
        guard
    } else {
        None
    };
    match name {
        "browse_tools" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or("Missing 'query'")?;
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(5)
                .clamp(1, 8);
            let tools = tool_catalog::browse(ctx.pool, query, limit as usize).await?;
            let mut bytes = 0;
            let entries: Vec<_> = tools
                .into_iter()
                .map(|tool| json!(tool))
                .take_while(|entry| {
                    bytes += entry.to_string().len() + 1;
                    bytes < 22_000
                })
                .collect();
            Ok(json!({"tools": entries}))
        }
        "use_tool" => invoke(ctx, args).await,
        "save_tool" => {
            let workspace = ctx
                .workspace_dir
                .ok_or("Saving tools requires a private managed workspace")?;
            let directory = std::path::Path::new(required(args, "directory")?);
            let fork = args.get("forked_from").and_then(Value::as_str);
            let summary = tool_catalog::save(
                ctx.pool,
                actor,
                &ctx.config.bash,
                ctx.sandbox,
                ctx.protected_paths,
                workspace,
                directory,
                fork,
            )
            .await?;
            Ok(json!({"status":"saved", "tool": summary}))
        }
        "attach_tool" | "detach_tool" | "swap_tool" => {
            let action = match name {
                "attach_tool" => PinAction::Attach(required(args, "name")?),
                "detach_tool" => PinAction::Detach(required(args, "name")?),
                _ => PinAction::Swap {
                    from: required(args, "from")?,
                    to: required(args, "to")?,
                },
            };
            let changed = tool_catalog::change_pin(ctx.pool, canvas, actor, action).await?;
            if changed {
                deliver_notices(ctx.pool, canvas, ctx.events).await;
            }
            Ok(json!({"operation": name, "changed": changed}))
        }
        "recommend_tool" => {
            let name = required(args, "name")?;
            let reason = required(args, "reason")?;
            tool_catalog::recommend(ctx.pool, actor, name, reason).await?;
            Ok(json!({"status":"recommended", "name": name}))
        }
        _ => Err("Unknown catalog operation".into()),
    }
}

pub(crate) async fn deliver_notices(pool: &sqlx::SqlitePool, canvas: &str, events: &EventBus) {
    if let Err(error) = tool_catalog::drain_notices(pool, canvas, 32).await {
        tracing::warn!(%error, "catalog pin notices remain queued");
    }
    if let Err(error) = notice::deliver_to_idle(pool, events).await {
        tracing::warn!(%error, "pin notices wait for housekeeping");
    }
}

#[cfg(test)]
mod tests {
    use crate::db;
    use crate::interrupt::{self, InterruptCause};
    use crate::prefix::NoticeKind;
    use crate::test_support::{agent, pool, queued, tap};
    use crate::tools::test_rig::Rig;
    use crate::tools::{ToolContext, ToolResult};
    use serde_json::json;

    #[tokio::test]
    async fn a_delivered_pin_notice_reaches_subscribers_as_its_stored_row() {
        let pool = pool().await;
        let owner = agent(&pool, "owner").await.id;
        let bus = crate::events::EventBus::channel(8).0;
        let tap = tap(&bus, &owner).await;
        sqlx::query(
            "INSERT INTO tool_pin_notices(id,canvas,agent,body,created_at) VALUES('n','c',?,'Pinned `x`',1)",
        )
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        super::deliver_notices(&pool, "c", &bus).await;
        let order = db::HistoryOrder::Asc;
        let rows = db::get_history_entries(&pool, &owner, 10, 0, order).await;
        let entry = rows.unwrap().remove(0);
        let live = json!({"type": "agent_history_updated", "agent_id": owner, "entry": entry});
        assert_eq!(queued(&tap), [live]);
    }

    /// A row behind the batch would hide its answer from the turn that reruns it.
    #[tokio::test]
    async fn a_pin_notice_waits_for_an_unconsumed_batch_with_all_the_others() {
        let pool = pool().await;
        let owner = agent(&pool, "owner").await.id;
        let bus = crate::events::EventBus::channel(8).0;
        let tap = tap(&bus, &owner).await;
        let ask = db::NewMessage::new(&db::MessageSender::System, &owner, "ask");
        let ask = db::create_message(&pool, ask).await.unwrap().id;
        let question = genai::chat::ChatMessage::user("ask");
        db::append_history_message(&pool, &owner, &question, Some(&ask), None)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        crate::prefix::notice::queue_on(&mut conn, &owner, NoticeKind::Identity, "renamed")
            .await
            .unwrap();
        drop(conn);
        let pin = "INSERT INTO tool_pin_notices(id,canvas,agent,body,created_at) VALUES('n','c',?,'pinned',1)";
        sqlx::query(pin).bind(&owner).execute(&pool).await.unwrap();

        super::deliver_notices(&pool, "c", &bus).await;
        assert!(queued(&tap).is_empty());
        let rows = db::get_history_messages(&pool, &owner).await.unwrap();
        assert_eq!(rows.len(), 1);
        db::mark_message_processed(&pool, &ask).await.unwrap();
        super::deliver_notices(&pool, "c", &bus).await;
        let shown = queued(&tap);
        let shown: Vec<_> = shown
            .iter()
            .map(|event| &event["entry"]["content"][0]["Text"])
            .collect();
        assert_eq!(shown, ["renamed", "pinned"]);
    }

    #[tokio::test]
    async fn stopped_scout_refuses_curation_but_still_browses() {
        let rig = Rig::empty().await;
        let (tx, _rx) = tokio::sync::watch::channel(None);
        assert!(interrupt::install_turn_channel(
            &rig.interrupts,
            "scout",
            tx
        ));
        interrupt::signal(&rig.interrupts, "scout", InterruptCause::Terminated);
        let args = json!({"query": "q", "name": "n", "from": "a", "to": "b", "reason": "r"});
        for (is_scout, tool, refused) in [
            (true, "save_tool", true),
            (true, "attach_tool", true),
            (true, "detach_tool", true),
            (true, "swap_tool", true),
            (true, "recommend_tool", true),
            (true, "browse_tools", false),
            (true, "use_tool", false),
            (false, "attach_tool", false),
            (false, "recommend_tool", false),
        ] {
            let ctx = ToolContext {
                ephemeral_parent_id: is_scout.then_some("parent"),
                ..rig.ctx("scout")
            };
            let result = super::exec(&ctx, tool, &args).await;
            let stopped =
                matches!(&result, ToolResult::Error(e) if e == "Tool Scout review was stopped");
            assert_eq!(stopped, refused, "{tool} scout={is_scout}");
        }
    }
}
