//! The tool list an epoch advertises and where each name dispatches.
use crate::context::ingress::RequestTools;
use genai::chat::Tool;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

/// Where a call by an advertised name goes, by id: renames do not break it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Route {
    Builtin,
    Http { integration: String },
    Mcp { integration: String, tool: String },
}

/// An epoch's final tool definitions, in the order they are sent.
pub struct ToolSet {
    /// The definitions with their request cost.
    pub(crate) request: RequestTools,
    pub routes: BTreeMap<String, Route>,
    /// Names whose schema carries the task-description field.
    pub labeled: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Body {
    tools: Vec<Tool>,
    routes: BTreeMap<String, Route>,
    labeled: BTreeSet<String>,
}

impl ToolSet {
    pub fn new(
        definitions: Vec<Tool>,
        routes: BTreeMap<String, Route>,
        labeled: BTreeSet<String>,
    ) -> std::io::Result<Self> {
        let request = RequestTools::new(definitions)?;
        Ok(Self {
            request,
            routes,
            labeled,
        })
    }

    pub fn definitions(&self) -> &[Tool] {
        &self.request.defs
    }

    pub(super) fn to_body(&self) -> serde_json::Result<String> {
        #[derive(Serialize)]
        struct Body<'a> {
            tools: &'a [Tool],
            routes: &'a BTreeMap<String, Route>,
            labeled: &'a BTreeSet<String>,
        }
        serde_json::to_string(&Body {
            tools: self.definitions(),
            routes: &self.routes,
            labeled: &self.labeled,
        })
    }

    /// The set stored under `digest`, parsed and measured once per process.
    pub(super) fn from_body(digest: &str, body: &str) -> std::io::Result<Arc<Self>> {
        const CAPACITY: usize = 64;
        static SETS: LazyLock<Mutex<HashMap<String, Arc<ToolSet>>>> =
            LazyLock::new(Default::default);
        let sets = || SETS.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(set) = sets().get(digest) {
            return Ok(set.clone());
        }
        let Body {
            tools,
            routes,
            labeled,
        } = serde_json::from_str(body)?;
        let set = Arc::new(Self::new(tools, routes, labeled)?);
        let mut sets = sets();
        if sets.len() >= CAPACITY {
            sets.clear();
        }
        sets.insert(digest.to_owned(), set.clone());
        Ok(set)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Pins the stored format: a field added without a serde default would fail
    /// the next turn of every agent that an older build gave a prefix.
    #[test]
    fn a_set_stored_by_an_older_build_is_still_readable() {
        let tools = r#"[{"name":"read_file","description":"Read","schema":{"type":"object","properties":{"path":{"type":"string"}}}},{"name":"ping","strict":false},{"name":{"WebSearch":null}}]"#;
        let routes = r#"{"board":{"kind":"mcp","integration":"i2","tool":"list"},"ping":{"kind":"http","integration":"i1"},"read_file":{"kind":"builtin"}}"#;
        let stored = format!(r#"{{"tools":{tools},"routes":{routes},"labeled":["read_file"]}}"#);
        let set = ToolSet::from_body("older-build", &stored).unwrap();
        assert_eq!(serde_json::to_string(set.definitions()).unwrap(), tools);
        assert_eq!(serde_json::to_string(&set.routes).unwrap(), routes);
        assert_eq!(set.labeled, BTreeSet::from(["read_file".to_string()]));
    }

    #[test]
    fn a_stored_set_restores_every_definition_byte_for_byte() {
        let mut definitions = crate::tools::get_tool_definitions();
        let schema = json!({"type": "object", "required": ["z", "a"], "properties": {
            "z": {"type": "number", "maximum": 0.1}, "a": {"enum": ["雪", "\"q\"", null]}}});
        definitions.push(
            Tool::new("http_tool")
                .with_schema(schema)
                .with_strict(false),
        );
        definitions.push(Tool::new_web_search());
        let mut labeled = crate::tools::task_metadata::decorate(&mut definitions);
        labeled.insert("http_tool".into());
        let mcp = Route::Mcp {
            integration: "i2".into(),
            tool: "list".into(),
        };
        let http = Route::Http {
            integration: "i1".into(),
        };
        let routes = BTreeMap::from([
            ("bash".to_string(), Route::Builtin),
            ("http_tool".to_string(), http),
            ("mcp_board_list".to_string(), mcp),
        ]);
        let sent = serde_json::to_string(&definitions).unwrap();
        let labeled = labeled.into_iter().collect();
        let set = ToolSet::new(definitions, routes.clone(), labeled).unwrap();

        let body = set.to_body().unwrap();
        let restored = ToolSet::from_body("round-trip", &body).unwrap();
        assert_eq!(serde_json::to_string(restored.definitions()).unwrap(), sent);
        assert_eq!(restored.to_body().unwrap(), body);
        assert_eq!(restored.routes, routes);
        assert_eq!(restored.labeled, set.labeled);
        let cost = |set: &ToolSet| crate::context::ingress::tally([], &set.request);
        assert_eq!(
            format!("{:?}", cost(&restored)),
            format!("{:?}", cost(&set))
        );

        let again = ToolSet::from_body("round-trip", "not read again").unwrap();
        assert!(Arc::ptr_eq(&again, &restored));
        assert!(ToolSet::from_body("unreadable", "{}").is_err());
    }
}
