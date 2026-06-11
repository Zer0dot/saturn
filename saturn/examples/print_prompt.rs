//! Print the default per-agent system prompt to stdout for inspection.
//!
//! Usage:
//!   cargo run --example print_prompt                          # workspace mode, default uploads dir
//!   cargo run --example print_prompt -- legacy                # legacy mode
//!   cargo run --example print_prompt -- workspace /data/uploads
//!
//! Renders the prompt a fresh unspecialized agent would see — no role, no
//! workstream, no GitHub connection — so you can read exactly what the
//! LLM gets on every turn. The second arg overrides the uploads directory
//! templated into the FILES block; defaults to `/app/uploads` for parity
//! with the standalone Docker image.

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
