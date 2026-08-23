//! Saturn dev harness: a scripted stand-in LLM plus a CLI that boots a real
//! runtime against it, so a live instance costs no provider tokens and
//! answers deterministically.

pub mod mock;
pub mod openai;
pub mod render;
pub mod script;
pub mod sse;
pub mod watch;

/// The script `saturnctl up` writes when given no `--script`. Lives here, not
/// in the binary, so a test can hold the compiled-in copy against the file.
pub const DEFAULT_SCRIPT: &str = include_str!("../scripts/echo.toml");
