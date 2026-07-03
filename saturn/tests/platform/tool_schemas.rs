//! Locks the tool-definition shape every provider sees.
//!
//! genai's Anthropic adapter special-cases tool name `web_search`, stamping a
//! native builtin and dropping `input_schema` — this 400s on strict gateways
//! and bypasses Saturn's handler, so no builtin may use that name (ours is
//! `search_web`); genai also serializes `Tool.schema` verbatim, so every
//! builtin needs `Some(object)` or strict providers reject it too.

use saturn::tools::get_tool_definitions;

/// Tool names genai's Anthropic adapter rewrites into provider-native builtins
/// (dropping the schema). Keep in sync with genai's anthropic `adapter_impl`.
const GENAI_ANTHROPIC_RESERVED_NAMES: &[&str] = &["web_search"];

#[test]
fn no_builtin_tool_name_collides_with_genai_anthropic_builtins() {
    let collisions: Vec<String> = get_tool_definitions()
        .into_iter()
        .map(|t| t.name.as_str().to_string())
        .filter(|n| GENAI_ANTHROPIC_RESERVED_NAMES.contains(&n.as_str()))
        .collect();
    assert!(
        collisions.is_empty(),
        "builtin tool name(s) collide with genai's Anthropic native builtins (schema gets \
         stripped → 2013 on strict providers, native-tool bypass on Claude): {collisions:?}"
    );
}

#[test]
fn every_builtin_tool_has_a_nonnull_object_input_schema() {
    let offenders: Vec<String> = get_tool_definitions()
        .into_iter()
        .filter(|t| !matches!(&t.schema, Some(v) if v.is_object()))
        .map(|t| format!("{:?}", t.name))
        .collect();
    assert!(
        offenders.is_empty(),
        "tools with a missing/non-object input_schema (will 400 on strict providers): {offenders:?}"
    );
}
