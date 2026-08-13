//! Scripted stand-in LLM. Point a Saturn `[models.*]` `endpoint` at it and
//! the whole runtime dispatches for free, instantly, deterministically.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use saturn_harness::mock::{router, MockState};
use saturn_harness::script::Script;

const USAGE: &str = "\
mockllm — scripted OpenAI-compatible provider for the Saturn harness

USAGE:
    mockllm [--port <n>] [--script <path>] [--record <path>]

OPTIONS:
    --port <n>       Port to bind on 127.0.0.1 (0 = pick a free one). Default 0.
    --script <path>  TOML reply script. Omitted = always answer \"Done.\".
    --record <path>  Write each request+reply as JSONL (truncated at start).
    -h, --help       Print this help.

The bound port is printed to stdout as `mockllm listening on 127.0.0.1:<port>`.";

struct Args {
    port: u16,
    script: Option<PathBuf>,
    record: Option<PathBuf>,
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        port: 0,
        script: None,
        record: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut next = |flag: &str| -> Result<String> {
            it.next().with_context(|| format!("{flag} needs a value"))
        };
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--port" => args.port = next("--port")?.parse().context("--port must be a number")?,
            "--script" => args.script = Some(next("--script")?.into()),
            "--record" => args.record = Some(next("--record")?.into()),
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    Ok(Some(args))
}

#[tokio::main]
async fn main() -> Result<()> {
    let Some(args) = parse_args()? else {
        println!("{USAGE}");
        return Ok(());
    };

    let script = match &args.script {
        Some(p) => Script::load(p)?,
        None => Script::parse("")?,
    };
    let state = Arc::new(MockState::new(script, args.record.clone())?);
    let turns = state.turn_count();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", args.port))
        .await
        .with_context(|| format!("binding 127.0.0.1:{}", args.port))?;
    let port = listener.local_addr()?.port();

    // Stdout is how `saturnctl up` learns the port on `--port 0`; flush it
    // before serving or the parent blocks on an empty pipe.
    println!("mockllm listening on 127.0.0.1:{port} (turns={turns})");
    use std::io::Write;
    std::io::stdout().flush().ok();

    axum::serve(listener, router(state)).await?;
    Ok(())
}
