//! The request prefix: what a conversation's earlier requests sent, kept
//! byte-identical in every later one.
//!
//! `system` and the tool list come only from the agent's stored epoch
//! ([`store`]), messages only from history rows through [`project`]. A new
//! epoch starts when compaction deleted the row or the user's instructions
//! changed; everything else that changes is said in an appended [`notice`].

pub(crate) mod facts;
pub mod media;
pub mod notice;
mod project;
pub(crate) mod replay;
mod store;
mod tools;

pub use notice::{Notice, NoticeKind};
pub(crate) use project::project_row;
pub use project::{project, project_tools, Wire};
pub(crate) use store::ensure_if;
pub use store::{ensure, for_fork, Baked, BindingMode, Prefix, Rendered, Sent};
pub use tools::{Route, ToolSet};
