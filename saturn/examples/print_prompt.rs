//! Print the default per-agent system prompt to stdout for inspection.
//!
//! Usage: `cargo run --example print_prompt [workspace|legacy] [uploads_dir]`
//! (workspace mode and `/app/uploads` are the defaults). Shows the prompt a
//! fresh unspecialized agent sees — no role, workstream, or GitHub
//! connection — for inspecting exactly what the LLM gets each turn.

fn main() {
    let mode_arg = std::env::args().nth(1);
    let uploads_dir = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "/app/uploads".into());
    let workspace_mode = match mode_arg.as_deref() {
        None | Some("workspace") => true,
        Some("legacy") => false,
        Some(other) => {
            eprintln!("unknown mode: {other:?} (expected 'workspace' or 'legacy')");
            std::process::exit(2);
        }
    };
    println!(
        "{}",
        saturn::executor::render_default_system_prompt(workspace_mode, &uploads_dir)
    );
}
