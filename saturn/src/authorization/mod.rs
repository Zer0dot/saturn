use serde::{Deserialize, Serialize};

pub(crate) mod lineage;
pub(crate) mod scout;
pub(crate) mod store;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Context {
    pub grants: Vec<String>,
    pub restrictions: Vec<String>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    pub user: String,
    pub conversation: String,
    pub task: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub scope: Scope,
    pub global: Context,
    pub active: Context,
    pub revision: i64,
}
#[derive(Debug, Clone)]
pub(crate) struct Input {
    pub id: String,
    pub text: String,
    pub question: Option<String>,
    pub priority: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Changes {
    pub new_task: bool,
    pub retire: bool,
    pub add: Vec<Entry>,
    pub revoke: Vec<Entry>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub source: String,
    pub text: String,
    pub global: bool,
    pub restriction: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edit {
    pub owner: String,
    pub conversation: Option<String>,
    pub revision: i64,
    pub global: Option<Context>,
    pub active: Option<Context>,
    pub prefilter: Option<bool>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct View {
    pub owner: String,
    pub revision: i64,
    pub global: Context,
    pub active: Context,
    pub prefilter: bool,
    pub history: Vec<History>,
    pub blocked: bool,
    pub pending: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct History {
    pub source: String,
    pub text: String,
    pub global: bool,
    pub kind: String,
}
