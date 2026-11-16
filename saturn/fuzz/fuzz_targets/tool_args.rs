#![no_main]
//! LLM/MCP-supplied JSON tool arguments: parsers never panic and accepted
//! values satisfy the invariants their callers rely on.

use libfuzzer_sys::fuzz_target;
use saturn::fuzz_api::{repair_stringified_args, validate_tool_name};
use saturn::tools::create_schedule::parse_fire_spec;
use saturn::tools::integration_auth::parse_integration_id_arg;
use serde_json::Value;

const NOW: i64 = 1_800_000_000;

fuzz_target!(|data: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(data) {
        if validate_tool_name(raw) {
            assert!(
                !raw.is_empty() && raw.len() <= 64 && !raw.starts_with("mcp_"),
                "{raw:?}"
            );
        }
        if let Some(repaired) = repair_stringified_args(&Value::String(raw.to_string())) {
            assert!(repaired.is_object());
        }
    }
    let Ok(args) = serde_json::from_slice::<Value>(data) else {
        return;
    };
    let _ = parse_fire_spec(&args, NOW);
    if let Ok(id) = parse_integration_id_arg(&args) {
        assert!(!id.is_empty());
    }
    if let Ok(tool) = serde_json::from_value::<rmcp::model::Tool>(args) {
        let _ = saturn::mcp::translate_tool(&tool);
        let _ = saturn::mcp::translate_tool_namespaced("fuzz", &tool);
    }
});
