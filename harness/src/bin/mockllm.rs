//! Scripted stand-in LLM. Point a Saturn `[models.*]` `endpoint` at it and
//! the whole runtime dispatches for free, instantly, deterministically.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::serve::ListenerExt;
use saturn_harness::mock::{router, MockState, Pace};
use saturn_harness::script::Script;

const USAGE: &str = "\
mockllm — scripted OpenAI-compatible provider for the Saturn harness

USAGE:
    mockllm [--port <n>] [--script <path>] [--record <path>] [--no-bodies]
            [--pace <tokens/s>] [--ttfb-ms <n>] [--delta-tokens <n>]

OPTIONS:
    --port <n>          Port to bind on 127.0.0.1 (0 = pick a free one). Default 0.
    --script <path>     TOML reply script. Omitted = always answer \"Done.\".
    --record <path>     Write each request+reply as JSONL (truncated at start).
    --no-bodies         Record summaries only, without the request bodies.
    --pace <tokens/s>   Stream reply text at this rate. Omitted = all at once.
    --ttfb-ms <n>       Wait before the first streamed byte. Default 0.
    --delta-tokens <n>  Tokens per text delta when paced. Default 1.
    -h, --help          Print this help.

The bound port is printed to stdout as `mockllm listening on 127.0.0.1:<port>`.";

struct Args {
    port: u16,
    script: Option<PathBuf>,
    record: Option<PathBuf>,
    record_bodies: bool,
    /// Tokens per second.
    pace: Option<f64>,
    ttfb: Duration,
    delta_tokens: usize,
}

impl Args {
    fn delivery(&self) -> Pace {
        let per_frame = self.pace.map(|rate| self.delta_tokens as f64 / rate);
        Pace {
            ttfb: self.ttfb,
            per_frame: Duration::from_secs_f64(per_frame.unwrap_or(0.0)),
            delta_tokens: self.pace.map(|_| self.delta_tokens),
        }
    }
}

fn parse_args() -> Result<Option<Args>> {
    let mut args = Args {
        port: 0,
        script: None,
        record: None,
        record_bodies: true,
        pace: None,
        ttfb: Duration::ZERO,
        delta_tokens: 1,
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
            "--no-bodies" => args.record_bodies = false,
            "--pace" => {
                let rate: f64 = next("--pace")?.parse().context("--pace must be a number")?;
                if !(rate >= 0.001 && rate.is_finite()) {
                    bail!("--pace must be at least 0.001 tokens/s, got {rate}");
                }
                args.pace = Some(rate);
            }
            "--ttfb-ms" => {
                let ms = next("--ttfb-ms")?;
                args.ttfb =
                    Duration::from_millis(ms.parse().context("--ttfb-ms must be a number")?);
            }
            "--delta-tokens" => {
                let n = next("--delta-tokens")?;
                args.delta_tokens = n.parse().context("--delta-tokens must be a number")?;
                if args.delta_tokens == 0 {
                    bail!("--delta-tokens must be at least 1");
                }
            }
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
    let mut state = MockState::new(script, args.record.clone())?;
    state.pace = args.delivery();
    state.record_bodies = args.record_bodies;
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

    // Nagle would hold paced frames back for the client's delayed ACK.
    let listener = listener.tap_io(|socket| {
        let _ = socket.set_nodelay(true);
    });
    axum::serve(listener, router(Arc::new(state))).await?;
    Ok(())
}
