//! Locks the tool-definition shape every provider sees.
//!
//! 1. genai's Anthropic adapter special-cases certain tool *names* (currently
//!    just `web_search`): it stamps `type: web_search_20250305` and DROPS the
//!    `input_schema`. The result is a tool that strict gateways (MiniMax via
//!    OpenCode) reject with "function name or parameters is empty (2013)", and
//!    that on real Claude silently routes to Anthropic's native web search
//!    instead of Saturn's own handler. No builtin tool may use such a name —
//!    this is why the web-search tool is registered as `search_web`.
//! 2. genai serializes `Tool.schema` verbatim into `input_schema`, so every
//!    builtin must carry `Some(object)`; a missing schema also trips 2013 on
//!    strict providers.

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
